//! The authorization matrix, against a real deployment.
//!
//! The `ordo-host` binary boots on real Postgres with the fixture program
//! `authz_support/authz.ordo`. `authz_support::actors::build` makes every
//! actor through the real sign-in paths and every object through the real
//! ops. Then the suite runs, as cells:
//!
//! - **Ops × actors** ([`op_cells`]): every op the door may serve (the
//!   program's registry and `platform_ops::specs()`), times every actor, as
//!   a probe — the op's own HTTP method with one unknown parameter, so the
//!   door's decision shows (a parameter refusal means the caller got in) and
//!   nothing runs. The policy for each cell is [`policy::expect_op`].
//! - **Routes × actors** ([`route_cells`]): every route `runtime::door`
//!   mounts other than the op door, times every actor, by
//!   [`policy::expect_route`].
//! - **Header variations** ([`header_cells`]): one op, with `X-Ordo-Space`
//!   naming the other tenant, a foreign `Origin`, a missing bearer, a
//!   garbled bearer, and a bearer from another deployment's key.
//! - **Another space** ([`other_space_cells`]): every op again, by the owner
//!   of one tenant naming the other's. The door's one refusal, each time.
//! - **Driven** ([`driven_cells`]): every op run for real by an owner, a
//!   manager and a viewer, with parameters that name nobody, another
//!   tenant's people, and text a store must quote.
//! - **Rows** ([`ROWS`]): hand-written attack requests built from actors and
//!   objects, each with a safe answer, and the pen tester's catalog
//!   (`authz_support/catalog.rs`).
//!
//! **No internals** (owner, 2027-01-02): every answer of the op, route,
//! other-space and driven cells is read for what the deployment keeps to
//! itself (`authz_support/internals.rs`), unless the caller is the
//! deployment owner.
//!
//! Every cell names its expected outcome ([`policy::Expect`]) and a mark
//! ([`policy::Mark`]): `Holds` for documented behaviour, `KnownDefect` for a
//! cell whose real answer is a security defect (the suite still passes and
//! the defect is listed), `Unspecified` for one no document decides. A
//! `Holds` cell whose answer is not the expected one is a surprise and
//! fails. A marked cell whose answer IS the expected one is also a surprise:
//! the defect is fixed or the question answered, and the table must say so.
//!
//! **The route guard** ([`guard_every_route_and_op_is_in_the_policy`]): the
//! policy is read against the routes `runtime::door` actually mounts and the
//! ops the program and platform serve. A route or op with no policy fails
//! the suite, so a new one cannot ship untested.
//!
//! It boots one deployment and builds the world once (~35 s) and runs in
//! about 2 minutes, so it is `#[ignore]` and CI runs it by name
//! (`scripts/authz-matrix.sh`). Needs its own Postgres cluster
//! (`ORDO_PGDATA=$HOME/.ordo-pg/authz-matrix`, see the script).

mod authz_support;

use authz_support::actors::{self, World};
use authz_support::internals::{self, Internals};
use authz_support::policy::{self, Expect, Mark};
use authz_support::{routes, Answer, Deployment, FOREIGN, PAGE};
use serde_json::json;

/// One cell's judgement.
struct Cell {
    what: String,
    expect: Expect,
    mark: Mark,
    answer: Answer,
}

impl Cell {
    /// Did the door do what the policy said?
    fn matches(&self) -> bool {
        self.expect.holds(&self.answer)
    }

    /// A line for the diff table: what the door actually answered.
    fn saw(&self) -> String {
        let code = self.answer.code();
        if code.is_empty() {
            format!("{}", self.answer.status)
        } else {
            format!("{}/{}", self.answer.status, code)
        }
    }
}

/// The verdict over every cell: the surprises, and the marks that held.
#[derive(Default)]
struct Verdict {
    cells: usize,
    /// A `Holds` cell whose answer was not expected, or a marked cell whose
    /// answer WAS expected (the mark is stale).
    surprises: Vec<String>,
    defects: std::collections::BTreeMap<String, Vec<String>>,
    questions: std::collections::BTreeMap<String, Vec<String>>,
    /// Answers that carry the deployment's internals.
    leaks: Vec<String>,
    /// Ops a narrow caller may call that no fill got to work for them, each
    /// with what it answered: their real refusals went unread.
    not_reached: Vec<String>,
    /// How many were reached.
    reached: usize,
    /// The narrow callers' cells, and how many stopped short of the op.
    cells_narrow: usize,
    cells_short: usize,
}

impl Verdict {
    fn read(&mut self, what: &str, leaks: Vec<String>) {
        self.leaks
            .extend(leaks.into_iter().map(|l| format!("{what}: {l}")));
    }

    fn judge(&mut self, cell: Cell) {
        self.cells += 1;
        let ok = cell.matches();
        match cell.mark {
            Mark::Holds => {
                if !ok {
                    self.surprises.push(format!(
                        "{}: expected {:?}, saw {}",
                        cell.what,
                        cell.expect,
                        cell.saw()
                    ));
                }
            }
            Mark::KnownDefect(id) => {
                if ok {
                    self.defects
                        .entry(id.to_string())
                        .or_default()
                        .push(format!("{} (saw {})", cell.what, cell.saw()));
                } else {
                    self.surprises.push(format!(
                        "{}: marked KNOWN_DEFECT {id} but the defect is gone (expected {:?}, saw {})",
                        cell.what,
                        cell.expect,
                        cell.saw()
                    ));
                }
            }
            Mark::Unspecified(id) => {
                self.questions
                    .entry(id.to_string())
                    .or_default()
                    .push(format!("{} (saw {})", cell.what, cell.saw()));
            }
        }
    }
}

/// Every op the door may serve, probed by every actor in its own space.
fn op_cells(d: &Deployment, w: &World, hidden: &Internals, v: &mut Verdict) {
    let program = ordo_conformance::Fixture::from_source(authz_support::SOURCE, "").unwrap();
    for (op, kind) in routes::ops(&program) {
        let (_, method) = ordo_api::router::method_for(kind);
        for (actor, _) in policy::ACTORS {
            let a = w.actor(actor);
            let token = a.token.clone().unwrap_or_default();
            // The identity service's tokens meet a different answer in the
            // home space and in a tenant (plan 4.3), so each is probed in both.
            let spaces: Vec<&str> = if policy::in_both_spaces(actor) {
                vec![authz_support::HOME, w.var("T1")]
            } else {
                vec![a.space.as_str()]
            };
            for space in spaces {
                let answer =
                    actors::op(d, space, &token, method, &op, &json!({"zzAuthzProbe": "1"}));
                let (expect, mark) = policy::expect_op_in(&op, kind, actor, space);
                let what = format!("op {op} [{actor}] in {space}");
                v.read(&what, hidden.leaks(actor, space, "", &answer));
                v.read(&what, internals::layers_told(actor, &op, &answer));
                v.judge(Cell {
                    what,
                    expect,
                    mark,
                    answer,
                });
            }
        }
    }
}

/// Every op, by the owner of one tenant naming the other's: no op answers a
/// caller from another space, and none says more than the door's one refusal.
fn other_space_cells(d: &Deployment, w: &World, hidden: &Internals, v: &mut Verdict) {
    let program = ordo_conformance::Fixture::from_source(authz_support::SOURCE, "").unwrap();
    for (op, kind) in routes::ops(&program) {
        let (_, method) = ordo_api::router::method_for(kind);
        for (actor, theirs) in [("owner", "T2"), ("t2_owner", "T1")] {
            let a = w.actor(actor);
            let space = w.var(theirs);
            let token = a.token.clone().unwrap_or_default();
            let answer = actors::op(d, space, &token, method, &op, &json!({"zzAuthzProbe": "1"}));
            let what = format!("op {op} [{actor}] in another space");
            v.read(&what, hidden.leaks(actor, &a.space, space, &answer));
            v.read(&what, internals::layers_told(actor, &op, &answer));
            v.judge(Cell {
                what,
                expect: Expect::Denied,
                mark: Mark::Holds,
                answer,
            });
        }
    }
}

/// The tenant ops no fill gets past their first lookup, and why. Printed by
/// every run. Their refusals are read all the same.
const NOT_DRIVEN: &[(&str, &str)] = &[];

/// Every op run for real, for what its answer and its refusals say. Run
/// last: some of these land and change the tenant.
///
/// A cell is judged only for internals: other suites say what each op does.
/// So the sweep cannot go quiet, each op must also be shown to have run:
///
/// - An op of the deployment's own refuses a tenant's owner in one sentence,
///   the same whatever the parameters say, so it read none of them.
/// - Any other op the owner may call must, for one fill, succeed or refuse
///   with something other than the door's refusal, the parameter check's or
///   `not_found`. One that does not is in [`NOT_DRIVEN`] with its reason.
fn driven_cells(d: &Deployment, w: &World, hidden: &Internals, v: &mut Verdict) {
    let program = ordo_conformance::Fixture::from_source(authz_support::SOURCE, "").unwrap();
    let mut answers = std::collections::BTreeMap::<String, usize>::new();
    let shape = [
        "400/bound_violation",
        "400/invalid_param",
        "400/param_type_mismatch",
    ];
    let olga = &w.people["olga"];
    // A session kept since the world was built may be past its touch.
    let owner = actors::step_up(d, &olga.device, &olga.token);
    for op in internals::specs(&program) {
        let (_, method) = ordo_api::router::method_for(op.kind);
        let mut saw = Vec::new();
        let mut last = String::new();
        let mut told = std::collections::BTreeSet::new();
        for actor in ["viewer", "manager", "owner"] {
            let a = w.actor(actor);
            let token = match actor {
                "owner" => owner.clone(),
                _ => a.token.clone().unwrap_or_default(),
            };
            for fill in internals::FILLS {
                let mut params = internals::params(&op, *fill, w);
                if actor == "owner" && matches!(fill, internals::Fill::Own) {
                    internals::name_real_ones(d, w, olga, &owner, &op, &mut params);
                }
                let answer = actors::op(d, &a.space, &token, method, &op.name, &params);
                let what = format!("driven {} [{actor}] {fill:?}", op.name);
                let sent = params.to_string();
                v.read(&what, hidden.leaks(actor, &a.space, &sent, &answer));
                v.read(&what, internals::layers_told(actor, &op.name, &answer));
                *answers
                    .entry(format!("{} {}", answer.status, answer.code()))
                    .or_default() += 1;
                if answer.status >= 500 {
                    eprintln!("{what}: {} {}", answer.status, answer.text());
                }
                if actor == "owner" {
                    v.surprises.extend(internals::kept_back(&op.name, &answer));
                    last = answer.text();
                    saw.push(format!("{}/{}", answer.status, answer.code()));
                    if !shape.contains(&saw[saw.len() - 1].as_str()) {
                        told.insert(format!("{} {}", answer.status, answer.text()));
                    }
                }
                v.cells += 1;
            }
        }
        let class = policy::op_class(&op.name).expect("the guard checked every op has a class");
        let (expect, _) = policy::expect_op_in(&op.name, op.kind, "owner", w.var("T1"));
        if expect != Expect::Pass {
            continue;
        }
        if policy::the_deployments_own(&op.name, class) {
            if told.len() != 1 || saw.iter().any(|s| s.starts_with("200")) {
                v.surprises.push(format!(
                    "driven {}: the deployment's own op answers a tenant's owner more than one \
                     refusal: {told:?}",
                    op.name
                ));
            }
            continue;
        }
        let door = [
            "0/",
            "403/access_denied",
            "403/presence_required",
            "404/not_found",
        ];
        let quiet = saw
            .iter()
            .all(|s| door.contains(&s.as_str()) || shape.contains(&s.as_str()));
        match NOT_DRIVEN.iter().find(|(name, _)| *name == op.name) {
            Some((name, why)) if quiet => eprintln!("not driven: {name}: {why}"),
            Some((name, _)) => v.surprises.push(format!(
                "driven {name}: it ran, saw {saw:?}; take it off `NOT_DRIVEN`"
            )),
            None if quiet => v.surprises.push(format!(
                "driven {}: no fill reached its work, saw {saw:?}, the last {last}. Give it a real object in \
                 `internals::name_real_ones`, or name it in `NOT_DRIVEN` with the reason",
                op.name
            )),
            None => {}
        }
    }
    eprintln!("driven cells by answer: {answers:#?}");
}

/// The callers who hold less than a seat, and where they call: each runs
/// every op the door admits them to, with every fill. An own fill names what
/// was shared, and must be answered, so the cells cannot go quiet.
fn narrow_cells(d: &Deployment, w: &World, hidden: &Internals, v: &mut Verdict) {
    let program = ordo_conformance::Fixture::from_source(authz_support::SOURCE, "").unwrap();
    for op in internals::specs(&program) {
        let (_, method) = ordo_api::router::method_for(op.kind);
        for actor in ["guest", "link", "link_password", "agent", "anonymous"] {
            let a = w.actor(actor);
            let (space, admitted) = if actor == "anonymous" {
                // The public path serves the deployment's own space only.
                let public = op.public != ordo_api::PublicMode::default();
                (authz_support::HOME, public)
            } else {
                let (expect, _) = policy::expect_op_in(&op.name, op.kind, actor, &a.space);
                (a.space.as_str(), expect == Expect::Pass)
            };
            if !admitted {
                continue;
            }
            let token = a.token.clone().unwrap_or_default();
            let mut saw = Vec::new();
            for fill in internals::FILLS {
                let mut params = internals::params(&op, *fill, w);
                if matches!(fill, internals::Fill::Own) && params.get("id").is_some() {
                    params["id"] = json!(w.var(match actor {
                        "guest" => "NOTE_SHARED",
                        "agent" => "NOTE_A",
                        _ => "NOTE_LINKED",
                    }));
                }
                let answer = actors::op(d, space, &token, method, &op.name, &params);
                let what = format!("driven {} [{actor}] {fill:?}", op.name);
                v.read(
                    &what,
                    hidden.leaks(actor, space, &params.to_string(), &answer),
                );
                v.read(&what, internals::layers_told(actor, &op.name, &answer));
                v.cells += 1;
                let door = ["access_denied", "unauthenticated", "token_missing"];
                if matches!(fill, internals::Fill::Own)
                    && (answer.status == 401 || door.contains(&answer.code().as_str()))
                {
                    v.surprises.push(format!(
                        "{what}: the door admits this caller and did not run the op, saw {} {}",
                        answer.status,
                        answer.text()
                    ));
                }
                saw.push(format!("{}/{}", answer.status, answer.code()));
            }
            // A 400 or a 404 says something of the request and nothing of
            // the caller, and a 401 or a 403 is the door's.
            let short = |s: &&String| ["400", "401", "403", "404"].contains(&&s[..3]);
            let stopped = saw.iter().filter(short).count();
            v.cells_short += stopped;
            v.cells_narrow += saw.len();
            if stopped == saw.len() {
                v.not_reached
                    .push(format!("{} [{actor}]: {saw:?}", op.name));
            } else {
                v.reached += 1;
            }
        }
    }
}

/// The deployment owner, as a person and as a machine key with the
/// deployment's grant, still reads every field the sweep finds nobody else
/// told. A machine key has no tenant, so it asks in the home space.
fn owner_cells(d: &Deployment, w: &World, v: &mut Verdict) {
    let program = ordo_conformance::Fixture::from_source(authz_support::SOURCE, "").unwrap();
    let specs = internals::specs(&program);
    for name in internals::layered() {
        let op = specs.iter().find(|s| s.name == name).expect("an op's spec");
        let (_, method) = ordo_api::router::method_for(op.kind);
        for actor in ["deployment_admin", "machine_key"] {
            let token = w.actor(actor).token.clone().unwrap_or_default();
            let mut saw = Vec::new();
            let mut told = None;
            for fill in internals::FILLS {
                let params = internals::params(op, *fill, w);
                let answer = actors::op(d, authz_support::HOME, &token, method, name, &params);
                v.cells += 1;
                told = told.or(internals::left_out(name, &answer));
                saw.push(format!("{} {}", answer.status, answer.text()));
            }
            let known = internals::NOT_ANSWERED.iter().find(|(n, _)| *n == name);
            match (told, known) {
                (Some(missing), None) if missing.is_empty() => {}
                (None, Some((_, why))) => eprintln!("not answered: {name} [{actor}]: {why}"),
                (told, _) => v.surprises.push(format!(
                    "{name} [{actor}]: the deployment owner is not told {told:?}; saw {saw:#?}"
                )),
            }
        }
    }
}

/// Every mounted route other than the op door, probed by every actor.
fn route_cells(d: &Deployment, w: &World, hidden: &Internals, v: &mut Verdict) {
    for r in routes::mounted() {
        if r.path == "/op/{name}" {
            continue;
        }
        let method = if r.method == "ANY" {
            "GET".to_string()
        } else {
            r.method.clone()
        };
        // A spent `/auth/logout` would end a live actor's session mid-run;
        // the dead actors run it as rows instead.
        if r.path == "/auth/logout" || r.path == "/auth/logout-all" {
            continue;
        }
        let path = fill_route(&r.path, w);
        for (actor, _) in policy::ACTORS {
            let a = w.actor(actor);
            let mut headers: Vec<(String, String)> = vec![
                ("Origin".into(), PAGE.into()),
                ("Content-Type".into(), "application/json".into()),
                ("X-Ordo-Space".into(), a.space.clone()),
            ];
            if let Some(t) = &a.token {
                headers.push(("Authorization".into(), format!("Bearer {t}")));
            }
            let body: &[u8] = if method == "GET" || method == "DELETE" {
                b""
            } else {
                br#"{"zzAuthzProbe":1}"#
            };
            let answer = d.raw(&method, &path, &headers, body);
            let (expect, mark) = policy::expect_route(&r.method, &r.path, actor);
            let what = format!("{} {} [{actor}]", r.method, r.path);
            v.read(&what, hidden.leaks(actor, &a.space, &path, &answer));
            v.judge(Cell {
                what,
                expect,
                mark,
                answer,
            });
        }
    }
}

fn fill_route(path: &str, w: &World) -> String {
    let p = path
        .replace("{connection}", "x")
        .replace("{name}", "zzAuthzProbe")
        .replace("{tenant}", w.var("T1"))
        .replace("{id}", "x")
        .replace("{stream}", "x")
        .replace("{key}", "x")
        .replace("{entity}/{field}/{id}", "files/plain/x")
        .replace("{handle}", w.var("HANDLE_A_PLAIN"));
    // `/security/events` and `/usage` need a `space` query to get past
    // their request check to the access check the matrix is probing.
    if p.starts_with("/security/events") || p.starts_with("/usage") {
        format!("{p}?space={}", w.var("T1"))
    } else {
        p
    }
}

/// Header variations on one op, read by every actor (`core/client.ts`'s
/// `myNotes` is the vehicle; a read with a row guard).
fn header_cells(d: &Deployment, w: &World, v: &mut Verdict) {
    let t1 = w.var("T1").to_string();
    let t2 = w.var("T2").to_string();
    for (actor, _) in policy::ACTORS {
        let a = w.actor(actor);
        let token = a.token.clone().unwrap_or_default();
        // A tenant the actor has no seat in: T2 for everyone, except
        // t2_owner (whose own tenant is T2), who is sent T1.
        let other = if *actor == "t2_owner" { &t1 } else { &t2 };
        let other = d.raw("GET", "/op/myNotes", &with(&token, other, PAGE), b"");
        v.judge(Cell {
            what: format!("header X-Ordo-Space=other [{actor}]"),
            expect: Expect::Denied,
            mark: Mark::Holds,
            answer: other,
        });
    }
    // A foreign Origin on a real caller's read: the door answers, and the
    // CORS layer does not hand the foreign page the answer.
    let a = w.actor("member_a");
    let token = a.token.clone().unwrap();
    let foreign = d.raw("GET", "/op/myNotes", &with(&token, &a.space, FOREIGN), b"");
    // The foreign page must not be handed the answer: the CORS layer gives
    // it no `Access-Control-Allow-Origin` of its own (`design-public-path`
    // §8). A browser then refuses the read.
    let acao = foreign.header("access-control-allow-origin");
    let leaked = acao == Some(FOREIGN) || acao == Some("*");
    v.judge(Cell {
        what: "header Origin=foreign carries no ACAO, member_a".into(),
        expect: Expect::Code(200, ""),
        mark: Mark::Holds,
        answer: Answer {
            status: if leaked { 0 } else { 200 },
            headers: vec![],
            body: vec![],
        },
    });
}

fn with(token: &str, space: &str, origin: &str) -> Vec<(String, String)> {
    let mut h = vec![
        ("Origin".to_string(), origin.to_string()),
        ("X-Ordo-Space".to_string(), space.to_string()),
        ("Accept".to_string(), "application/json".to_string()),
    ];
    if !token.is_empty() {
        h.push(("Authorization".to_string(), format!("Bearer {token}")));
    }
    h
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "boots a deployment; run with scripts/authz-matrix.sh"]
async fn authorization_matrix() {
    let t0 = std::time::Instant::now();
    // The identity service's keys, ahead of the boot: the door fetches them
    // when it starts.
    let issuer = authz_support::identity::Issuer::start();
    let mut settings = issuer.settings();
    settings.extend(authz_support::every_op_served("ordo_authz_matrix"));
    let extra: Vec<(&str, &str)> = settings.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut d = Deployment::boot_with("ordo_authz_matrix", &extra).await;
    let mut w = actors::build(&mut d, &issuer);
    actors::add_deployment_actors(&mut w, &issuer);
    eprintln!("world built in {:?}", t0.elapsed());

    guard_every_route_and_op_is_in_the_policy(&w);

    // An expired ticket, which the running host's own sweep removes.
    let pool = ordo_exec::Pool::connect(authz_support::cfg(&d.db))
        .await
        .expect("pool");
    let expired = r#""$ticket" WHERE "hash" = 'matrix-expired'"#;
    pool.rows(
        r#"INSERT INTO "$ticket" ("hash","purpose","issued_at","expires_at")
           VALUES ('matrix-expired', 'password', 0, 1)"#,
    )
    .await
    .expect("an expired ticket");

    let mut v = Verdict::default();
    let hidden = Internals::of(&d, &w, &issuer);
    hidden.sees_a_leak(w.var("T1"), w.var("T2"));
    op_cells(&d, &w, &hidden, &mut v);
    other_space_cells(&d, &w, &hidden, &mut v);
    route_cells(&d, &w, &hidden, &mut v);
    header_cells(&d, &w, &mut v);

    owner_cells(&d, &w, &mut v);

    // Rows: the extension point for replayed catalog attacks. Each row's
    // request is filled from the world and judged by its own `Expect`.
    for rowf in ROWS {
        let (what, method, path, headers, body, expect, mark) = rowf(&w);
        let h: Vec<(String, String)> = headers;
        let answer = d.raw(&method, &path, &h, &body);
        v.judge(Cell {
            what,
            expect,
            mark,
            answer,
        });
    }

    for o in authz_support::catalog::run(&d, &w) {
        v.judge(Cell {
            what: o.what,
            expect: o.expect,
            mark: o.mark,
            answer: o.answer,
        });
    }

    narrow_cells(&d, &w, &hidden, &mut v);
    driven_cells(&d, &w, &hidden, &mut v);

    // The sweep runs each minute, and the cells take longer.
    let left = pool.rows(&format!("SELECT 1 FROM {expired}")).await;
    if !left.expect("the tickets").is_empty() {
        v.surprises.push("an expired ticket was not swept".into());
    }

    report(&v);
    assert!(
        v.leaks.is_empty(),
        "{} answer(s) carry internals:\n{}",
        v.leaks.len(),
        v.leaks.join("\n")
    );
    eprintln!(
        "matrix: {} cells in {:?}; narrow callers: {} ops reached, {} not; {} of \
         their {} cells not reached",
        v.cells,
        t0.elapsed(),
        v.reached,
        v.not_reached.len(),
        v.cells_short,
        v.cells_narrow
    );
    assert!(
        v.surprises.is_empty(),
        "{} surprise(s):\n{}",
        v.surprises.len(),
        v.surprises.join("\n")
    );
}

fn report(v: &Verdict) {
    eprintln!("\n=== {} cells ===", v.cells);
    eprintln!("\nNOT REACHED by a narrow caller:");
    for op in &v.not_reached {
        eprintln!("  {op}");
    }
    if !v.defects.is_empty() {
        eprintln!("\nKNOWN_DEFECT:");
        for (id, cells) in &v.defects {
            let desc = policy::DEFECTS
                .iter()
                .find(|(d, _)| d == id)
                .map(|(_, t)| *t)
                .unwrap_or("");
            eprintln!("  [{id}] {desc}");
            for c in cells {
                eprintln!("      {c}");
            }
        }
    }
    if !v.questions.is_empty() {
        eprintln!("\nUNSPECIFIED:");
        for (id, cells) in &v.questions {
            let desc = policy::QUESTIONS
                .iter()
                .find(|(d, _)| d == id)
                .map(|(_, t)| *t)
                .unwrap_or("");
            eprintln!("  [{id}] {desc}");
            for c in cells {
                eprintln!("      {c}");
            }
        }
    }
    if !v.surprises.is_empty() {
        eprintln!("\nSURPRISES:");
        for s in &v.surprises {
            eprintln!("  {s}");
        }
    }
}

/// Every route the door mounts and every op it serves must have a policy.
/// A new route or op fails this, so it cannot ship untested.
fn guard_every_route_and_op_is_in_the_policy(w: &World) {
    let mut missing = Vec::new();
    for r in routes::mounted() {
        if r.path == "/op/{name}" {
            continue;
        }
        if policy::route_rule(&r.method, &r.path).is_none() {
            missing.push(format!("route {} {} ({})", r.method, r.path, r.file));
        }
    }
    let program = ordo_conformance::Fixture::from_source(authz_support::SOURCE, "").unwrap();
    for (op, _) in routes::ops(&program) {
        if policy::op_class(&op).is_none() {
            missing.push(format!("op {op}"));
        }
    }
    let _ = w;
    assert!(
        missing.is_empty(),
        "the door serves these, and the policy does not list them \
         (add them to authz_support/policy.rs):\n{}",
        missing.join("\n")
    );
}

/// A row builds one request from the world. Each returns what `raw` needs
/// plus its policy.
/// What a row returns: its name, method, path, headers, body, expected
/// answer and mark.
type Row = (
    String,
    String,
    String,
    Vec<(String, String)>,
    Vec<u8>,
    Expect,
    Mark,
);

type RowFn = fn(&World) -> Row;

/// How many tries each slowdown burst sends.
const GUESSES: usize = 12;

/// What try `n` of a guessing burst must answer (owner, 2026-10-25): the
/// first 5 are judged as wrong; the last waits. Between them a try is
/// refused either way: the first wait is 1 s on a whole-second clock, so a
/// try that lands just past a second boundary may be checked (and is then
/// counted, so the next wait is 2 s and the last try is surely refused).
fn guess_expect(n: usize, wrong: Expect) -> Expect {
    match n {
        1..=5 => wrong,
        GUESSES => Expect::Code(429, "too_many_attempts"),
        _ => Expect::Refused,
    }
}

/// Wrong password try `N` against one account. Before 2026-10-25, 200 went
/// through unslowed. An identifier nobody holds is slowed the same as a
/// real one, so the row tells a stranger nothing about accounts.
fn password_guess<const N: usize>(_: &World) -> Row {
    let body = json!({
        "method": "password",
        "kind": "password",
        "challenge": "pwd-ch-00000000000000000000000000000000",
        "identifier": "slow-target@example.test",
        "password": "a guess",
        "display": "Guess",
    });
    (
        format!("ROW guess {N}/{GUESSES} wrong password on one account"),
        "POST".into(),
        "/auth/complete".into(),
        vec![
            ("Origin".into(), PAGE.into()),
            ("Content-Type".into(), "application/json".into()),
        ],
        body.to_string().into_bytes(),
        guess_expect(N, Expect::Unauth),
        Mark::Holds,
    )
}

/// Wrong password try `N` against one share link. Before 2026-10-25, 60
/// went through in 13 s. The lock (`LINK_TRIES`) sits above the slowdown.
fn link_guess<const N: usize>(w: &World) -> Row {
    let body = json!({"link": w.var("LINK_PWD"), "password": "a guess"});
    (
        format!("ROW guess {N}/{GUESSES} wrong password on one share link"),
        "POST".into(),
        "/auth/link".into(),
        vec![
            ("Origin".into(), PAGE.into()),
            ("Content-Type".into(), "application/json".into()),
        ],
        body.to_string().into_bytes(),
        guess_expect(N, Expect::Code(401, "link_password_wrong")),
        Mark::Holds,
    )
}

const ROWS: &[RowFn] = &[
    // ── the guessing slowdown: one account, then one link ──
    password_guess::<1>,
    password_guess::<2>,
    password_guess::<3>,
    password_guess::<4>,
    password_guess::<5>,
    password_guess::<6>,
    password_guess::<7>,
    password_guess::<8>,
    password_guess::<9>,
    password_guess::<10>,
    password_guess::<11>,
    password_guess::<GUESSES>,
    link_guess::<1>,
    link_guess::<2>,
    link_guess::<3>,
    link_guess::<4>,
    link_guess::<5>,
    link_guess::<6>,
    link_guess::<7>,
    link_guess::<8>,
    link_guess::<9>,
    link_guess::<10>,
    link_guess::<11>,
    link_guess::<GUESSES>,
    // ── a forged bearer: another deployment's key over A's claims ──
    |w: &World| {
        let a = w.actor("foreign_key");
        (
            "ROW IDOR forged bearer from another deployment key".into(),
            "GET".into(),
            "/op/myNotes".into(),
            with(a.token.as_deref().unwrap_or(""), &a.space, PAGE),
            Vec::new(),
            Expect::Denied,
            Mark::Holds,
        )
    },
    // ── /auth/refresh with a foreign Origin: refused, cookie left whole ──
    |w: &World| {
        let cookie = w.var("COOKIE_OLGA").to_string();
        (
            "ROW CSRF /auth/refresh from a foreign Origin".into(),
            "POST".into(),
            "/auth/refresh".into(),
            vec![("Origin".into(), FOREIGN.into()), ("Cookie".into(), cookie)],
            Vec::new(),
            // A foreign origin is refused before the secret is touched
            // (`auth.rs::resume`): the `remember_off` edge code, and the
            // cookie is left whole so no page can sign a person out.
            Expect::Code(401, "remember_off"),
            Mark::Holds,
        )
    },
    // ── a forged deployment-key bearer carries no deployment reach ──
    |w: &World| {
        let a = w.actor("foreign_key");
        (
            "ROW forged bearer cannot reach a deployment op".into(),
            "GET".into(),
            "/op/std.deployment.tenants".into(),
            with(a.token.as_deref().unwrap_or(""), authz_support::HOME, PAGE),
            Vec::new(),
            Expect::Denied,
            Mark::Holds,
        )
    },
];
