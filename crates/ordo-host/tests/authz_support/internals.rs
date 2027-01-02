//! No answer carries the deployment's internals (owner, 2027-01-02).
//!
//! [`Internals`] holds what the running deployment must keep to itself: its
//! database's address and name, its directories, the identity service's
//! address, its keys, and, for a caller in one tenant, every other tenant's
//! ids and people. [`Internals::leaks`] looks for them in an answer, with
//! the words of the layers below (`ordo_api::error::reads_like_a_lower_layer`,
//! the one list).
//!
//! What the caller sent is theirs to read back, so a word in the request is
//! no leak. The deployment owner's own callers are not judged: their ops may
//! keep their detail.
//!
//! [`params`] fills an op's declared parameters, so a cell runs the op and
//! meets its real refusal. The ops come from the spec lists, so a new op is
//! swept without anyone adding it.

use ordo_api::{OpSpec, ParamTy};
use ordo_exec::PoolConfig;
use serde_json::{json, Map, Value};

use super::actors::{self, principal_of, Person, World};
use super::identity::Issuer;
use super::policy::{kind_of, Kind};
use super::{Answer, Deployment, MASTER, PAGE_KEY, TOKEN_KEY};

pub struct Internals {
    /// What it is, and its text.
    everyone: Vec<(&'static str, String)>,
    /// The tenant the id or person belongs to, and the text.
    tenants: Vec<(String, String)>,
}

impl Internals {
    pub fn of(d: &Deployment, w: &World, issuer: &Issuer) -> Internals {
        let pg = PoolConfig::from_env();
        let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("the workspace");
        let mut everyone = vec![
            ("the database's name", d.db.clone()),
            ("the database's address", format!("{}:{}", pg.host, pg.port)),
            ("the identity service's address", issuer.url.clone()),
            ("a loopback address", "127.0.0.1:".to_string()),
            ("the file store's directory", d.blobs.display().to_string()),
            ("the working directory", workspace.display().to_string()),
            (
                "the temporary directory",
                format!(
                    "{}/",
                    std::env::temp_dir()
                        .display()
                        .to_string()
                        .trim_end_matches('/')
                ),
            ),
            ("the master key", MASTER.to_string()),
            ("the token key", TOKEN_KEY.to_string()),
            ("the page key", PAGE_KEY.to_string()),
            (
                "a provider's secret",
                "matrix-discord-client-secret".to_string(),
            ),
        ];
        // `localhost` is also the app's own page here; a socket directory or
        // a named server is nobody's but the deployment's.
        if !["localhost", "127.0.0.1"].contains(&pg.host.as_str()) {
            everyone.push(("the database's host", pg.host.clone()));
        }
        let mut tenants: Vec<(String, String)> = ["T1", "T2"]
            .map(|t| (w.var(t).to_string(), w.var(t).to_string()))
            .to_vec();
        for (name, p) in &w.people {
            // Gus is a guest in T1 from a tenant of his own: T1 knows him.
            if *name == "gus" {
                continue;
            }
            tenants.push((p.space.clone(), p.member.clone()));
            tenants.push((p.space.clone(), principal_of(&p.token)));
        }
        for key in ["MEMBER", "PRINCIPAL", "NAME", "IDENTIFIER"] {
            let text = w.var(&format!("OUTSIDER_{key}")).to_string();
            // An empty word is in every answer and in every request, so it
            // would be looked for and never found.
            assert!(!text.trim().is_empty(), "OUTSIDER_{key} is empty");
            tenants.push((w.var("T2").to_string(), text));
        }
        Internals { everyone, tenants }
    }

    /// The check has teeth: each kind of leak is seen, and the caller's own
    /// tenant is not one.
    pub fn sees_a_leak(&self, own: &str, other: &str) {
        let says = |text: &str| {
            let answer = Answer {
                status: 400,
                headers: vec![],
                body: json!({"error": {"message": text}}).to_string().into_bytes(),
            };
            self.leaks("owner", own, "", &answer).len()
        };
        for (what, text) in &self.everyone {
            assert!(says(&format!("at {text}x")) > 0, "{what} goes unseen");
        }
        assert!(says(&format!("space {other}")) > 0);
        assert!(says("the ticket: ERROR: relation gone") > 0);
        assert!(says("connect: refused (os error 61)") > 0);
        assert_eq!(says(&format!("space {own} has no such member")), 0);
    }

    /// What `answer` says that `actor`, calling in `space`, may not read.
    /// `sent` is the request's own text.
    pub fn leaks(&self, actor: &str, space: &str, sent: &str, answer: &Answer) -> Vec<String> {
        if matches!(kind_of(actor), Kind::Deployment { .. } | Kind::Machine) {
            return Vec::new();
        }
        let text = answer.text();
        let others = self
            .tenants
            .iter()
            .filter(|(of, _)| of != space)
            .map(|(_, t)| ("another tenant's id or person", t));
        let mut out: Vec<String> = self
            .everyone
            .iter()
            .map(|(what, t)| (*what, t))
            .chain(others)
            .filter(|(_, t)| text.contains(t.as_str()) && !sent.contains(t.as_str()))
            .map(|(what, t)| format!("{what} (`{t}`)"))
            .collect();
        let mut said = Vec::new();
        strings(&answer.json(), &mut said);
        out.extend(
            said.iter()
                .filter(|s| ordo_api::error::reads_like_a_lower_layer(s))
                .map(|s| format!("a lower layer's words (`{s}`)")),
        );
        out
    }
}

/// The ops whose answers say which layer set a value, or name the program's
/// version, and the fields that do: the deployment owner's to read and
/// nobody else's (owner, 2027-01-02). Written out here and not read from
/// the host's own table, so a row dropped there fails the sweep.
const LAYERS: &[(&str, &[&str])] = &[
    ("std.space.sessionPolicy", SOURCES),
    ("std.space.setSessionPolicy", SOURCES),
    ("std.space.touches", &["level", "levelAsks", "decidedBy"]),
    ("std.space.setTouch", &["level", "levelAsks", "decidedBy"]),
    (
        "std.space.setShareLinkLifetime",
        &["source", "deploymentDefaultSecs"],
    ),
    ("std.space.setPasswordSlowdown", SLOWDOWN),
    ("std.space.setLinkPasswordLimits", LIMITS),
    ("std.space.version", &["version", "ordinal", "label"]),
    (
        "std.space.moveOffRevoked",
        &["from", "to", "ordinal", "chosenBy"],
    ),
];
const SOURCES: &[&str] = &[
    "tokenSecsSource",
    "maxSecsSource",
    "rememberSource",
    "rememberSecsSource",
    "rememberMaxSecsSource",
];
const LIMITS: &[&str] = &[
    "triesFrom",
    "triesRangeFrom",
    "lockSecsFrom",
    "lockSecsRangeFrom",
    "minLengthFrom",
    "minLengthRangeFrom",
];
const SLOWDOWN: &[&str] = &[
    "slowAfterFrom",
    "slowAfterRangeFrom",
    "slowCapSecsFrom",
    "slowCapSecsRangeFrom",
];

/// Ops of [`LAYERS`] the matrix cannot make answer the deployment owner,
/// and why. `families.rs` tests their rows.
pub const NOT_ANSWERED: &[(&str, &str)] = &[
    ("std.space.touches", NO_TOUCHES),
    ("std.space.setTouch", NO_TOUCHES),
    (
        "std.space.moveOffRevoked",
        "no version is revoked here, and the home space is no tenant",
    ),
];
const NO_TOUCHES: &str = "the home space chooses none, and the op is not open to the deployment \
                          owner in a tenant: they read `std.deployment.tenantTouches`";

/// The deployment owner's own callers still read every field of [`LAYERS`],
/// with its value: what the answer left out or said wrongly. `None`: this
/// caller did not get an answer with rows.
pub fn left_out(op: &str, answer: &Answer) -> Option<Vec<String>> {
    let (_, fields) = LAYERS.iter().find(|(name, _)| *name == op)?;
    let json = answer.json();
    if answer.status != 200 || json["rows"].as_array().is_none_or(Vec::is_empty) {
        return None;
    }
    let row = &json["rows"][0];
    Some(
        fields
            .iter()
            .filter(|f| !is_its_value(f, &row[*f]))
            .map(|f| format!("{f}={}", row[*f]))
            .collect(),
    )
}

/// Is `v` what the home space's field holds? The layer that set a value is
/// named by its word, and the version by what the deployment runs. A missing
/// field reads as null.
fn is_its_value(field: &str, v: &Value) -> bool {
    match field {
        "deploymentDefaultSecs" => {
            v.as_u64() == Some(ordo_host::settings_declared::SHARE_LINK_DEFAULT.default())
        }
        "version" => v.as_str().is_some_and(|s| !s.is_empty()),
        "ordinal" => v.as_u64() == Some(1),
        "label" => v.as_str() == Some(HOME_LABEL),
        _ => v
            .as_str()
            .is_some_and(|w| ["deployment", "app", "tenant"].contains(&w)),
    }
}

/// The label [`super::super::owner_cells`] gives the version the home space
/// runs, so its field has a value to read.
pub const HOME_LABEL: &str = "matrix-label";

/// Ops that say what a tenant may choose within, and the field that does:
/// their owner reads it in the write's answer as in the read's.
const RANGES: &[(&str, &str)] = &[
    ("std.space.admission", "ceiling"),
    ("std.space.setAdmission", "ceiling"),
];

/// A range of [`RANGES`] that an answer with rows kept from its tenant.
pub fn range_kept_back(op: &str, answer: &Answer) -> Option<String> {
    let (_, field) = RANGES.iter().find(|(name, _)| *name == op)?;
    let json = answer.json();
    let row = json["rows"].as_array()?.first()?;
    row[field]
        .is_null()
        .then(|| format!("{op}: its owner is not told `{field}`"))
}

/// The ops of [`LAYERS`].
pub fn layered() -> impl Iterator<Item = &'static str> {
    LAYERS.iter().map(|(name, _)| *name)
}

/// What `op` told `actor` of the layers above their tenant: a field of
/// [`LAYERS`], or a refusal, of any op, naming a setting or an op of the
/// deployment owner's. Nothing for the deployment owner's own actors.
pub fn layers_told(actor: &str, op: &str, answer: &Answer) -> Vec<String> {
    if matches!(kind_of(actor), Kind::Deployment { .. } | Kind::Machine) {
        return Vec::new();
    }
    let fields = LAYERS
        .iter()
        .find(|(name, _)| *name == op)
        .map_or(&[][..], |(_, fields)| *fields);
    let json = answer.json();
    let mut keys = Vec::new();
    field_names(&json["rows"], &mut keys);
    let mut out: Vec<String> = keys
        .into_iter()
        .filter(|k| fields.contains(&k.as_str()))
        .map(|k| format!("the deployment owner's field `{k}`"))
        .collect();
    let message = json["error"]["message"].as_str().unwrap_or_default();
    if ["ORDO_", "std.deployment.", "`ordo touches"]
        .iter()
        .any(|w| message.contains(w))
    {
        out.push(format!("the deployment owner's setting (`{message}`)"));
    }
    out
}

fn field_names(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Array(a) => a.iter().for_each(|v| field_names(v, out)),
        Value::Object(o) => o.iter().for_each(|(k, v)| {
            out.push(k.clone());
            field_names(v, out);
        }),
        _ => {}
    }
}

fn strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|v| strings(v, out)),
        Value::Object(o) => o.values().for_each(|v| strings(v, out)),
        _ => {}
    }
}

/// Every op's spec: the program's and the platform's.
pub fn specs(program: &ordo_conformance::Fixture) -> Vec<OpSpec> {
    let mut out = ordo_host::build_specs(program);
    out.extend(ordo_host::platform_ops::specs());
    out.sort_by(|a, b| (order(a), &a.name).cmp(&(order(b), &b.name)));
    out.dedup_by(|a, b| a.name == b.name);
    out
}

/// Reads, then writes, then the writes that can end a caller's own reach:
/// every op is met while its caller can still call it.
fn order(op: &OpSpec) -> u8 {
    const LAST: &[&str] = &[
        "std.space.resetOpAccess",
        "std.space.setMemberAccess",
        "std.space.setOpAccess",
        "std.space.setOrigins",
        "std.space.setSessionPolicy",
        "std.space.setTouch",
    ];
    match op.name.as_str() {
        "std.space.leave" => 3,
        "std.space.delete" => 4,
        n if LAST.contains(&n) => 2,
        _ if op.kind == ordo_api::OpKind::Read => 0,
        _ => 1,
    }
}

/// What a cell fills an op's parameters with.
#[derive(Clone, Copy, Debug)]
pub enum Fill {
    /// The required ones, naming nobody and nothing.
    Nobody,
    /// Every one, naming another tenant's people and rows.
    Theirs,
    /// Every one, with text no store takes without quoting.
    Odd,
    /// Every one, naming the caller's own tenant's people and rows, so the
    /// op finds what it is asked about.
    Own,
}

pub const FILLS: &[Fill] = &[Fill::Nobody, Fill::Theirs, Fill::Odd, Fill::Own];

pub fn params(op: &OpSpec, fill: Fill, w: &World) -> Value {
    let mut out = Map::new();
    for p in &op.params {
        if matches!(fill, Fill::Nobody) && !p.required {
            continue;
        }
        let value = match &p.ty {
            ParamTy::Int => json!(1),
            ParamTy::Money { .. } | ParamTy::Decimal { .. } => json!("1"),
            ParamTy::Date => json!("2027-01-01"),
            ParamTy::Datetime => json!("2027-01-01T00:00:00Z"),
            ParamTy::Bool => json!(!matches!(fill, Fill::Nobody)),
            ParamTy::Duration => json!("1d"),
            ParamTy::Uri => json!("https://nobody.example"),
            ParamTy::Json => json!({}),
            ParamTy::Blob => json!("0".repeat(32)),
            ParamTy::Text { max_len: Some(n) } => {
                json!(text(&p.name, fill, w)
                    .chars()
                    .take(*n as usize)
                    .collect::<String>())
            }
            ParamTy::Id | ParamTy::Text { .. } => json!(text(&p.name, fill, w)),
            _ => json!("zz"),
        };
        out.insert(p.name.clone(), value);
    }
    Value::Object(out)
}

/// Put ids of objects that exist in `params`, made now by the owner of T1:
/// each op gets its own, so one that ends its object costs no other.
pub fn name_real_ones(
    d: &Deployment,
    w: &World,
    owner: &Person,
    token: &str,
    op: &OpSpec,
    sent: &mut Value,
) {
    let run = |name: &str, sent: Value| {
        let a = actors::op(d, &owner.space, token, "POST", name, &sent);
        assert_eq!(a.status, 200, "{name} for {}: {}", op.name, a.text());
        a.json()["rows"][0].clone()
    };
    let listed = |name: &str, field: &str| {
        let a = actors::op(d, &owner.space, token, "GET", name, &json!({}));
        let rows = a.json()["rows"].as_array().cloned().unwrap_or_default();
        rows.iter()
            .find_map(|r| r[field].as_str())
            .unwrap_or_else(|| panic!("{name} lists no {field}: {}", a.text()))
            .to_string()
    };
    let id_of = |row: &Value| {
        ["created", "id"]
            .iter()
            .find_map(|k| row[*k].as_str())
            .unwrap_or_else(|| panic!("no id in {row}"))
            .to_string()
    };
    let note = || actors::note(d, owner, "driven");
    let request = || {
        let ask = json!({
            "space": owner.space, "agent": super::AGENT, "person": owner.member,
            "ops": ["myNotes"], "hours": 2,
        });
        let a = d.auth("/auth/delegation/request", &ask, None);
        assert_eq!(a.status, 201, "a delegation request: {}", a.text());
        a.json()["request"].as_str().expect("request").to_string()
    };
    for p in &op.params {
        let real = match (op.name.as_str(), p.name.as_str()) {
            ("deleteNote" | "editNote" | "noteById", "id") => note(),
            (_, "note") if matches!(p.ty, ParamTy::Id) => note(),
            (_, "request") => request(),
            (_, "delegation") => {
                let row = run("std.delegation.approve", json!({"request": request()}));
                row["delegation"]
                    .as_str()
                    .unwrap_or_else(|| panic!("no delegation in {row}"))
                    .to_string()
            }
            (_, "group") => {
                let row = run("std.space.createGroup", json!({"name": actors::stamp()}));
                row["group"]
                    .as_str()
                    .unwrap_or_else(|| panic!("no group in {row}"))
                    .to_string()
            }
            (_, "link") => actors::link_with(d, owner, token, &note(), json!({})).1,
            ("std.space.revokeInvitation", "id") => {
                run(
                    "std.space.invite",
                    json!({"role": "viewer", "expires": "1d"}),
                );
                listed("std.space.invitations", "id")
            }
            // Gus took a share of Ann's when the world was built.
            ("std.space.revokeShare", "seat") => listed("std.space.shares", "seat"),
            (name, "id") if name.starts_with("std.") && name.matches('.').count() == 2 => {
                let entity = name.split('.').nth(1).unwrap_or_default();
                let create = format!("std.{entity}.create");
                let program = ordo_conformance::Fixture::from_source(super::SOURCE, "").unwrap();
                let Some(spec) = specs(&program).into_iter().find(|s| s.name == create) else {
                    continue;
                };
                let mut row = params(&spec, Fill::Own, w);
                for p in &spec.params {
                    if p.name == "note" {
                        row["note"] = json!(note());
                    }
                }
                id_of(&run(&create, row))
            }
            _ => continue,
        };
        sent[&p.name] = json!(real);
    }
    // These two end a tie between two objects, so it is made first.
    match op.name.as_str() {
        "std.space.removeFromGroup" => {
            run("std.space.addToGroup", sent.clone());
        }
        "revokeNotesAccess" => {
            let mut grant = sent.clone();
            grant["level"] = json!("read");
            run("grantNotesAccess", grant);
        }
        _ => {}
    }
}

fn text(name: &str, fill: Fill, w: &World) -> String {
    // A closed word or a list gets one the op takes, so the cell meets the
    // refusal behind the shape check.
    match name {
        "role" => return "viewer".into(),
        "op" | "ops" => return "myNotes".into(),
        "entity" => return "notes".into(),
        "expires" | "lifetime" => return "1d".into(),
        "level" => return "read".into(),
        "kind" => return "oidc".into(),
        "grantee" => return "viewer".into(),
        "situation" => return "membership".into(),
        "touch" => return "on".into(),
        "region" if !matches!(fill, Fill::Odd) => return "us-east-1".into(),
        "bucket" if !matches!(fill, Fill::Odd) => return "matrix-bucket".into(),
        "keyPrefix" if !matches!(fill, Fill::Odd) => return "matrix".into(),
        _ => {}
    }
    match fill {
        Fill::Nobody => "zz_nobody".into(),
        Fill::Odd => r#"zz'"\;%--"#.into(),
        Fill::Own => match name {
            "member" | "person" => w.var("MEMBER_RON").into(),
            "principal" | "to" => principal_of(&w.people["ron"].token),
            "space" | "tenant" | "from" | "confirm" => w.var("T1").into(),
            _ => w.var("NOTE_A").into(),
        },
        Fill::Theirs => match name {
            "member" | "person" => w.var("OUTSIDER_MEMBER").into(),
            "principal" | "to" => w.var("OUTSIDER_PRINCIPAL").into(),
            "identifier" => w.var("OUTSIDER_IDENTIFIER").into(),
            "space" | "tenant" | "from" => w.var("T2").into(),
            _ => w.var("NOTE_T2").into(),
        },
    }
}
