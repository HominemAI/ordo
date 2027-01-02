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

use super::actors::{principal_of, World};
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
}

pub const FILLS: &[Fill] = &[Fill::Nobody, Fill::Theirs, Fill::Odd];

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

fn text(name: &str, fill: Fill, w: &World) -> String {
    // A closed word or a list gets one the op takes, so the cell meets the
    // refusal behind the shape check.
    match name {
        "role" => return "viewer".into(),
        "op" | "ops" => return "myNotes".into(),
        "entity" => return "notes".into(),
        "expires" => return "1d".into(),
        "level" => return "read".into(),
        "kind" => return "oidc".into(),
        "grantee" => return "viewer".into(),
        "situation" => return "membership".into(),
        "touch" => return "on".into(),
        _ => {}
    }
    match fill {
        Fill::Nobody => "zz_nobody".into(),
        Fill::Odd => r#"zz'"\;%--"#.into(),
        Fill::Theirs => match name {
            "member" | "person" => w.var("MEMBER_CARL").into(),
            "principal" | "to" => principal_of(&w.people["carl"].token),
            "space" | "tenant" | "from" => w.var("T2").into(),
            _ => w.var("NOTE_T2").into(),
        },
    }
}
