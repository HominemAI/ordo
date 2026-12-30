//! Grants to other Ordo deployments (`plan-federation-grants.md` §3, step G1).
//!
//! The granter's file writes what each grantee may call through its door:
//!
//! ```text
//! grant note_viewer {
//!   std.notes.get
//!   /add.*/
//!   !addAdmin
//! }
//! ```
//!
//! A line is an exact op name, a `/regex/` that must match the whole name,
//! or `*`; `!` before it takes ops away. Read top to bottom, the last line
//! that matches an op decides, and an op no line matches is not granted.
//!
//! What this module does, at every apply and every plan:
//!
//! - [`expand`] each block against the program's own ops, the derived
//!   `std.<entity>.get` and `.list` included. The door (G3) checks only the
//!   expanded list.
//! - Refuse, by name and with the fix, a pattern that matches nothing, a
//!   pattern that is not a regex, and a `grant provider` that names
//!   something other than a sign-in connection to Ordo's identity service.
//! - Warn, naming the line, of a line that changes nothing: a `!x` with
//!   nothing above granting `x`, or a line a later line overrides. The apply
//!   goes on (owner ruling 2026-11-26, `federation-build-5-choices-from-steps`
//!   ask 4: the likely cause is a typo or a wrong order).
//! - Show each grant's list and what changed against the serving version
//!   ("note_viewer gains addReaction, matches /add.*/"), and the setting
//!   `ORDO_GRANTEE_<NAME>_CLIENT` that ties the name to a grantee.
//! - [`store`] the expanded lists with the version, in [`TABLE`].
//!
//! The door enforces the stored lists (`peer_door` in the host, step G3). An
//! unset setting is a warning here: the apply goes on, and the door refuses
//! the calls that grant would cover, naming the setting.

use std::collections::{BTreeMap, BTreeSet};

use ordo_exec::{Pool, PoolError};
use ordo_schema::grant_reach::{decide, Matcher};
use ordo_syntax::{GrantDecl, GrantPattern};
use serde_json::Value;

/// Where each version's expanded grants are kept: one row per grant.
pub const TABLE: &str = "$granteegrant";

/// [`TABLE`] and the name it had before "consumer" became "grantee"
/// (owner, 2026-12-12), carried over in place ([`crate::renamed_table`]).
pub const RENAMED: crate::renamed_table::Renamed = crate::renamed_table::Renamed {
    old: "$consumergrant",
    new: TABLE,
};

const DDL: &str = r#"CREATE TABLE IF NOT EXISTS "$granteegrant" (
  "version"   text NOT NULL,
  "grant"     text NOT NULL,
  "provider"  boolean NOT NULL,
  "as_itself" boolean NOT NULL,
  "ops"       text NOT NULL,
  PRIMARY KEY ("version", "grant", "provider")
)"#;

/// A pattern this program's ops never match.
pub const MATCHES_NOTHING: &str = "grant_matches_nothing";
/// A line whose removal leaves the grant the same. A plan warning, not a
/// refusal.
pub const CHANGES_NOTHING: &str = "grant_line_changes_nothing";
/// A `/…/` that is not a regex.
pub const PATTERN_INVALID: &str = "grant_pattern_invalid";
/// `grant provider <name>` where `<name>` is not a sign-in connection to
/// Ordo's identity service.
pub const PROVIDER_NOT_IDENTITY_SERVICE: &str = "grant_provider_not_identity_service";
/// `ORDO_GRANTEE_<NAME>_CLIENT` and its earlier name `ORDO_CONSUMER_<NAME>_CLIENT`
/// both set, to different ids.
pub const SETTING_TWICE: &str = "grant_setting_set_twice";
/// `ORDO_GRANTEE_<NAME>_CLIENT` names an API key's name, not a deployment.
pub const SETTING_NAMES_A_KEY: &str = "grant_setting_names_a_key";

/// The setting that ties a grant's name to the grantee's id at the
/// identity service: `ORDO_GRANTEE_<NAME>_CLIENT`, never in the file (ids
/// differ per environment; owner ruling 2026-11-14).
pub fn client_env(name: &str) -> String {
    format!("ORDO_GRANTEE_{}_CLIENT", name.to_ascii_uppercase())
}

/// [`client_env`] as it was named before "consumer" became "grantee"
/// (owner, 2026-12-12): `ORDO_CONSUMER_<NAME>_CLIENT`, still read when the
/// new name is unset.
pub fn old_client_env(name: &str) -> String {
    format!("ORDO_CONSUMER_{}_CLIENT", name.to_ascii_uppercase())
}

/// The grantee's client id the setting ties grant `name` to: the one
/// reading of [`client_env`], with [`old_client_env`] read when it is
/// unset. Both set to different ids is refused, naming both: the plan and
/// the apply refuse it, and every other reader takes it as unset.
pub fn tied_client(
    name: &str,
    var: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<String>, ordo_env::RenamedBoth> {
    ordo_env::renamed(&client_env(name), &old_client_env(name), var)
}

/// What is wrong with a setting that ties grant `name` to a handle only an
/// API key may have: the door refuses every call from such a deployment.
/// The plan and the boot both say it.
pub fn tied_to_a_key_name(name: &str, var: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let id = tied_client(name, var).ok().flatten()?;
    let env = client_env(name);
    crate::grant_keys::is_key_name(&id).then(|| {
        format!(
            "{env}={id}, and a name that begins `{}` is an API key's at this deployment, so \
             every call from the deployment `{id}` would be refused. Fix: register that \
             deployment at the identity service under another handle and set {env} to it; or \
             unset {env}, when an API key is what calls (a key is tied to its grant when it is \
             issued)",
            crate::grant_keys::NAME_PREFIX
        )
    })
}

/// `std.person.tenants`: the spaces of the person a call is made for, a
/// platform op every deployment serves (`ordo_host::platform_ops`).
pub const PERSON_TENANTS: &str = "std.person.tenants";

/// `std.space.setGrantee`: a tenant's owner lets a calling space of a
/// grantee in (`crate::space_grantees`). It comes with every grant marked
/// `as itself`, with no line ([`WITH_AS_ITSELF`]).
pub const SET_GRANTEE: &str = crate::space_grantees::SET_GRANTEE;

/// The ops a grant marked `as itself` grants with no line naming them
/// (owner, 2026-12-24, ask 13: "Make it implicit"): letting a calling space
/// in, and turning it off. A grant without `as itself` never gets them.
/// Naming one in such a grant is still legal and means the same.
/// [`expand`] is the one place they are added.
pub const WITH_AS_ITSELF: [&str; 1] = [SET_GRANTEE];

/// What the plan says decided an op in [`WITH_AS_ITSELF`] that no line
/// names.
pub const COMES_WITH_AS_ITSELF: &str = "comes with `as itself`";

/// The platform ops a grant may name, besides the program's own. Each is
/// called by a grantee for a person only, and acts for that person alone:
///
/// - `std.person.tenants`, a read of the person's own spaces (owner,
///   2026-12-06, `federation-build-5-choices-from-steps` ask 35: the app
///   learns a person's spaces at the granter by asking the granter);
/// - `std.space.setGrantee`, a write: the person, as owner of the space,
///   lets in the calling space they call from (owner, 2026-12-15,
///   `federation-service-calls-past-own-space` asks 1 and 7). The door
///   takes it only from a grant marked `as itself`, which grants it with
///   no line ([`WITH_AS_ITSELF`]).
///
/// Only a line that names one exactly grants it: a pattern, `*` included,
/// matches the program's own ops only, so no grant written before gains
/// one unasked.
pub const GRANTABLE_PLATFORM_OPS: [&str; 2] = [PERSON_TENANTS, SET_GRANTEE];

/// Each grantable platform op's shape, as `std.peer.grant` answers a
/// granted op's: its name, its kind and its parameters.
pub fn platform_op_shape(op: &str) -> Option<Value> {
    match op {
        PERSON_TENANTS => Some(serde_json::json!({ "op": op, "kind": "read", "params": [] })),
        SET_GRANTEE => Some(serde_json::json!({
            "op": op,
            "kind": "write",
            "params": [
                { "name": "grantee", "type": "text", "required": true },
                { "name": "from", "type": "text", "required": true },
                { "name": "on", "type": "bool", "required": true },
            ],
        })),
        _ => None,
    }
}

/// Does `op` take a refinement at the granter's door? A grantable platform
/// op does not: its answer is one person's own and small, and it is read
/// whole.
pub fn takes_refinement(op: &str) -> bool {
    !GRANTABLE_PLATFORM_OPS.contains(&op)
}

/// One grant, expanded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expanded {
    pub name: String,
    pub provider: bool,
    pub as_itself: bool,
    /// The ops granted, sorted.
    pub ops: Vec<String>,
}

impl Expanded {
    /// The header as written: `grant note_viewer`, `grant billing as
    /// itself`, `grant provider hominem`.
    pub fn header(&self) -> String {
        match (self.provider, self.as_itself) {
            (true, _) => format!("grant provider {}", self.name),
            (false, true) => format!("grant {} as itself", self.name),
            (false, false) => format!("grant {}", self.name),
        }
    }

    /// The ops this grant holds because it is marked `as itself`
    /// ([`WITH_AS_ITSELF`]), named or not: what each disclosure of a grant
    /// marks as coming with the mark.
    pub fn comes_with_as_itself(&self) -> Vec<&'static str> {
        if self.as_itself && !self.provider {
            WITH_AS_ITSELF.to_vec()
        } else {
            Vec::new()
        }
    }

    fn key(&self) -> (bool, String) {
        (self.provider, self.name.clone())
    }
}

/// One grant expanded, with the line that decided each op it grants, for
/// the plan's "gains X, matches /…/".
#[derive(Debug, Clone)]
pub struct Expansion {
    pub grant: Expanded,
    /// Op to the text of the line that granted it.
    pub by: BTreeMap<String, String>,
    /// One plan warning per line that changes nothing, naming the line and
    /// the fix.
    pub warnings: Vec<String>,
}

/// One refusal: its class and the whole line the plan prints, ending with
/// the fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub class: &'static str,
    pub text: String,
}

/// Expand one grant against `ops`, the program's own op names. Every
/// problem is returned, not only the first.
pub fn expand(g: &GrantDecl, ops: &[String]) -> Result<Expansion, Vec<Refusal>> {
    // A grantable platform op is in reach of a line that grants it by its
    // exact name ([`GRANTABLE_PLATFORM_OPS`]), and of no pattern unless one
    // does. A `!` line naming it does not bring it in reach: otherwise
    // `!std.person.tenants` then `*` would grant it through the pattern.
    let mut reach: Vec<String> = ops.to_vec();
    for p in GRANTABLE_PLATFORM_OPS {
        let named = g
            .lines
            .iter()
            .any(|l| !l.negated && matches!(&l.pattern, GrantPattern::Op(n) if n == p));
        if named && !reach.iter().any(|o| o == p) {
            reach.push(p.to_string());
        }
    }
    reach.sort();
    let ops = &reach[..];
    let header = g.header();
    let mut refusals = Vec::new();
    let at = |i: usize| format!("line {} `{}`", g.lines[i].span.line, g.lines[i].text());
    let matchers: Vec<Matcher> = g
        .lines
        .iter()
        .enumerate()
        .map(|(i, l)| {
            Matcher::of(&l.pattern).unwrap_or_else(|e| {
                let why = e.to_string();
                let why = why.lines().last().unwrap_or("").trim().to_string();
                refusals.push(Refusal {
                    class: PATTERN_INVALID,
                    text: format!(
                        "{PATTERN_INVALID} in `{header}`, {}: not a pattern ({why}). Fix: \
                         write a Rust `regex` between the slashes, such as `/add.*/`, or \
                         name the op exactly",
                        at(i)
                    ),
                });
                Matcher::Broken
            })
        })
        .collect();
    let negated = ordo_schema::grant_reach::negated(g);
    let all = decide(&matchers, &negated, ops, None);
    let mut warnings = Vec::new();

    for (i, m) in matchers.iter().enumerate() {
        if matches!(m, Matcher::Broken) {
            continue;
        }
        let matched: Vec<&String> = ops.iter().filter(|o| m.matches(o)).collect();
        if matched.is_empty() {
            let fix = match &g.lines[i].pattern {
                GrantPattern::Op(_) => "name an op this program declares, or remove the line",
                _ => "change the pattern to match an op this program declares, or remove the line",
            };
            refusals.push(Refusal {
                class: MATCHES_NOTHING,
                text: format!(
                    "{MATCHES_NOTHING} in `{header}`, {}: no op of this program matches it. \
                     Fix: {fix}",
                    at(i)
                ),
            });
            continue;
        }
        let without: BTreeSet<String> = decide(&matchers, &negated, ops, Some(i))
            .into_keys()
            .collect();
        let with: BTreeSet<String> = all.keys().cloned().collect();
        if without != with {
            continue;
        }
        // The line decides nothing. Overridden: a later line matches every
        // op it matches. Otherwise it repeats what the lines above (or no
        // line) already answer.
        let later = |op: &str| (i + 1..matchers.len()).find(|j| matchers[*j].matches(op));
        let overriders: BTreeSet<usize> = matched.iter().filter_map(|o| later(o)).collect();
        let text = if matched.iter().all(|o| later(o).is_some()) {
            let by: Vec<String> = overriders.iter().map(|j| at(*j)).collect();
            format!(
                "warning     {CHANGES_NOTHING} in `{header}`, {}: every op it matches is decided \
                 by a later line ({}). Fix: remove it, or move it below the line that overrides it",
                at(i),
                by.join(", ")
            )
        } else {
            let what = if g.lines[i].negated {
                "none of the ops it matches is granted above it"
            } else {
                "every op it matches is granted without it"
            };
            format!(
                "warning     {CHANGES_NOTHING} in `{header}`, {}: {what}. Fix: remove the line",
                at(i)
            )
        };
        warnings.push(text);
    }
    if !refusals.is_empty() {
        return Err(refusals);
    }
    let mut by: BTreeMap<String, String> = all
        .iter()
        .map(|(op, i)| (op.clone(), g.lines[*i].text()))
        .collect();
    // A grant marked `as itself` brings the let-in op with it, named or
    // not (owner, 2026-12-24, ask 13). The one place it is added.
    if g.as_itself && !g.provider {
        for op in WITH_AS_ITSELF {
            by.entry(op.to_string())
                .or_insert_with(|| COMES_WITH_AS_ITSELF.to_string());
        }
    }
    Ok(Expansion {
        grant: Expanded {
            name: g.name.name.clone(),
            provider: g.provider,
            as_itself: g.as_itself,
            ops: by.keys().cloned().collect(),
        },
        by,
        warnings,
    })
}

// Who reads a table through this door is read below evolution, which
// names it in a plan; the old paths stay.
pub use ordo_schema::grant_reach::{readers_of, tables_read};

/// The program's own ops, from its compiled document: every authored op and
/// every derived `std.<entity>.*`, sorted.
pub fn program_ops(doc: &Value) -> Vec<String> {
    let mut ops: Vec<String> = doc["ops"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o["op"].as_str().map(str::to_string))
        .collect();
    ops.sort();
    ops.dedup();
    ops
}

/// Is the sign-in connection `name` one to Ordo's identity service? It is
/// when it is an OIDC connection (`ORDO_AUTH_<NAME>_KIND=oidc`) whose issuer
/// is the identity service's origin (`ORDO_IDENTITY_ORIGIN`). A preset
/// (Google, Microsoft) never is. `Err` says why not, with the fix.
pub fn provider_is_identity_service(
    name: &str,
    var: &dyn Fn(&str) -> Option<String>,
) -> Result<(), String> {
    let p = ordo_signin::federation::prefix(name);
    let get = |k: &str| {
        var(&format!("{p}{k}"))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let origin_env = ordo_signin::identity_keys::ISSUER_ENV;
    let trim = |s: &str| s.trim().trim_end_matches('/').to_string();
    if let Some(preset) = get("PRESET") {
        return Err(format!(
            "`{name}` is the `{preset}` preset ({p}PRESET), an outside provider: everything \
             registered there is anyone. Fix: name the connection to Ordo's identity service, \
             or write a grant for each grantee: `grant <name> {{ … }}`"
        ));
    }
    match get("KIND").as_deref() {
        Some("oidc") => {}
        Some(other) => {
            return Err(format!(
                "`{name}` is a `{other}` connection ({p}KIND), not Ordo's identity service. \
                 Fix: name the OIDC connection whose {p}ISSUER is the identity service"
            ))
        }
        None => {
            return Err(format!(
                "`{name}` is not a sign-in connection of this deployment: {p}KIND is unset. \
                 Fix: set {p}KIND=oidc and {p}ISSUER to Ordo's identity service, or name the \
                 connection that is"
            ))
        }
    }
    let Some(origin) = var(origin_env).map(|v| trim(&v)).filter(|v| !v.is_empty()) else {
        return Err(format!(
            "`{name}` cannot be told to be Ordo's identity service: {origin_env} is unset. \
             Fix: set {origin_env} (and {}) to the identity service this deployment uses",
            ordo_signin::identity_keys::URL_ENV
        ));
    };
    match get("ISSUER").map(|i| trim(&i)) {
        Some(issuer) if issuer == origin => Ok(()),
        Some(issuer) => Err(format!(
            "`{name}` is an outside OIDC provider: its issuer `{issuer}` ({p}ISSUER) is not \
             Ordo's identity service `{origin}` ({origin_env}), and everything registered at an \
             outside provider is anyone. Fix: name the connection to the identity service, or \
             write a grant for each grantee: `grant <name> {{ … }}`"
        )),
        None => Err(format!(
            "`{name}` has no issuer: {p}ISSUER is unset. Fix: set it to Ordo's identity \
             service, `{origin}`"
        )),
    }
}

/// What the plan and the apply learned about the program's grants.
#[derive(Debug, Clone, Default)]
pub struct GrantReport {
    pub expanded: Vec<Expanded>,
    /// Every refusal, one line each, ending with the fix.
    pub refusals: Vec<Refusal>,
    /// What the plan shows: each grant's list, its changes against the
    /// serving version, and its setting.
    pub notes: Vec<String>,
}

impl GrantReport {
    /// The refusal lines, for the host's `apply_op::ApplyRefused::Grant`.
    pub fn refusal_lines(&self) -> Vec<String> {
        self.refusals.iter().map(|r| r.text.clone()).collect()
    }
}

/// Expand every grant of `schema` against `ops`, check each `grant
/// provider`, and write the plan's lines against `serving`, the expanded
/// grants of the version serving now. `var` reads a setting.
pub fn check(
    grants: &[GrantDecl],
    ops: &[String],
    serving: &[Expanded],
    var: &dyn Fn(&str) -> Option<String>,
) -> GrantReport {
    let mut r = GrantReport::default();
    let before: BTreeMap<(bool, String), &Expanded> =
        serving.iter().map(|e| (e.key(), e)).collect();
    let mut seen: BTreeSet<(bool, String)> = BTreeSet::new();
    for g in grants {
        if g.provider {
            if let Err(why) = provider_is_identity_service(&g.name.name, var) {
                r.refusals.push(Refusal {
                    class: PROVIDER_NOT_IDENTITY_SERVICE,
                    text: format!("{PROVIDER_NOT_IDENTITY_SERVICE} in `{}`: {why}", g.header()),
                });
            }
        }
        let x = match expand(g, ops) {
            Ok(x) => x,
            Err(rs) => {
                r.refusals.extend(rs);
                continue;
            }
        };
        r.notes.extend(x.warnings.iter().cloned());
        let e = &x.grant;
        seen.insert(e.key());
        // A provider grant is labelled as such: `grant ids` and `grant
        // provider ids` are 2 grants.
        let label = if e.provider {
            format!("provider {}", e.name)
        } else {
            e.name.clone()
        };
        let who = if e.provider {
            "every deployment registered at this identity service, on behalf of a person"
        } else if e.as_itself {
            "on behalf of a person or as itself"
        } else {
            "on behalf of a person"
        };
        let listed: Vec<String> = e
            .ops
            .iter()
            .map(|op| match x.by.get(op).map(String::as_str) {
                Some(COMES_WITH_AS_ITSELF) => format!("{op} ({COMES_WITH_AS_ITSELF})"),
                _ => op.clone(),
            })
            .collect();
        r.notes.push(format!(
            "grant       {label}: {} op(s), {who}: {}",
            e.ops.len(),
            listed.join(", ")
        ));
        match before.get(&e.key()) {
            None => r.notes.push(format!("grant       {label}: new")),
            Some(b) => {
                let old: BTreeSet<&String> = b.ops.iter().collect();
                let new: BTreeSet<&String> = e.ops.iter().collect();
                for op in new.difference(&old) {
                    let line = x.by.get(*op).cloned().unwrap_or_default();
                    let how = if line == **op {
                        "named".to_string()
                    } else if line == COMES_WITH_AS_ITSELF {
                        line
                    } else {
                        format!("matches {line}")
                    };
                    r.notes
                        .push(format!("grant       {label} gains {op}, {how}"));
                }
                for op in old.difference(&new) {
                    r.notes.push(format!("grant       {label} loses {op}"));
                }
                if b.as_itself != e.as_itself {
                    r.notes.push(format!(
                        "grant       {label}: {}",
                        if e.as_itself {
                            "now allows calls as itself"
                        } else {
                            "no longer allows calls as itself"
                        }
                    ));
                }
            }
        }
        if !e.provider {
            let env = client_env(&e.name);
            match tied_client(&e.name, var) {
                Err(both) => r.refusals.push(Refusal {
                    class: SETTING_TWICE,
                    text: format!("{SETTING_TWICE} in `grant {}`: {both}", e.name),
                }),
                Ok(Some(id)) if crate::grant_keys::is_key_name(&id) => {
                    let why = tied_to_a_key_name(&e.name, var).unwrap_or_default();
                    r.refusals.push(Refusal {
                        class: SETTING_NAMES_A_KEY,
                        text: format!("{SETTING_NAMES_A_KEY} in `grant {}`: {why}", e.name),
                    });
                }
                Ok(Some(id)) => r.notes.push(format!("grant       {}: {env}={id}", e.name)),
                Ok(None) => r.notes.push(format!(
                    "warning     grant {}: {env} is not set, so no grantee is tied to it. Set it \
                     to the grantee's client id at the identity service. Until then the door \
                     refuses every call that grant would cover",
                    e.name
                )),
            }
        } else if let Some(issuer) = var(&format!(
            "{}ISSUER",
            ordo_signin::federation::prefix(&e.name)
        ))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        {
            // Who it reaches: any deployment that service vouches for, and
            // only with a person (step G6).
            r.notes.push(format!(
                "grant       {label}: any deployment registered at {issuer}, on behalf of a \
                 person; a call as itself needs a grant of its own"
            ));
        }
        r.expanded.push(x.grant);
    }
    for b in serving {
        if !seen.contains(&b.key()) && r.refusals.is_empty() {
            r.notes.push(format!(
                "grant       {}: removed; it granted {}",
                b.header(),
                b.ops.join(", ")
            ));
        }
    }
    r
}

async fn ensure(pool: &Pool) -> Result<(), PoolError> {
    RENAMED.carry_over(pool).await?;
    pool.rows(DDL).await.map(|_| ())
}

/// The expanded grants stored with `version`. None when nothing is stored.
pub async fn stored(pool: &Pool, version: &str) -> Result<Vec<Expanded>, PoolError> {
    let sql = format!(
        "SELECT \"grant\", \"provider\"::text, \"as_itself\"::text, \"ops\" FROM \"{TABLE}\" \
         WHERE \"version\" = {} ORDER BY \"provider\", \"grant\"",
        ordo_exec::sql_lit(version)
    );
    let rows = match RENAMED.read(pool, &sql).await {
        Ok(rows) => rows,
        Err(e) if e.is_missing_table() => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(rows
        .into_iter()
        .filter_map(|r| {
            let mut it = r.into_iter();
            let name = it.next()??;
            let provider = it.next()?? == "true";
            let as_itself = it.next()?? == "true";
            let ops: Vec<String> = serde_json::from_str(&it.next()??).ok()?;
            Some(Expanded {
                name,
                provider,
                as_itself,
                ops,
            })
        })
        .collect())
}

/// The expanded grants of the version serving now. None when nothing
/// serves or it stored none.
pub async fn serving(pool: &Pool) -> Result<Vec<Expanded>, PoolError> {
    let active = ordo_evolution::versions::Versions::on(pool)
        .active_version()
        .await
        .ok()
        .flatten();
    match active {
        Some(v) => stored(pool, &v).await,
        None => Ok(Vec::new()),
    }
}

/// Store `grants` as `version`'s, replacing what was stored for it.
pub async fn store(pool: &Pool, version: &str, grants: &[Expanded]) -> Result<(), PoolError> {
    if grants.is_empty()
        && !pool.table_exists(TABLE).await?
        && !pool.table_exists(RENAMED.old).await?
    {
        return Ok(());
    }
    ensure(pool).await?;
    let v = ordo_exec::sql_lit(version);
    // One string: the statements run as one implicit transaction, so a
    // reader never sees the version with half its grants.
    let mut sql = format!("DELETE FROM \"{TABLE}\" WHERE \"version\" = {v};");
    for g in grants {
        let ops = serde_json::to_string(&g.ops).unwrap_or_else(|_| "[]".into());
        sql.push_str(&format!(
            " INSERT INTO \"{TABLE}\" (\"version\", \"grant\", \"provider\", \"as_itself\", \"ops\") \
             VALUES ({v}, {}, {}, {}, {});",
            ordo_exec::sql_lit(&g.name),
            g.provider,
            g.as_itself,
            ordo_exec::sql_lit(&ops)
        ));
    }
    pool.rows(&sql).await.map(|_| ())
}

/// The program's grants, expanded and checked against the version serving
/// on `pool`, with the process environment's settings. What the plan and
/// the apply both call, so a plan refuses exactly what an apply would.
pub async fn plan(
    pool: &Pool,
    schema: &ordo_schema::Schema,
    doc: &Value,
) -> Result<GrantReport, PoolError> {
    plan_with(pool, schema, doc, &|k| std::env::var(k).ok()).await
}

/// [`plan`], reading each setting through `var`.
pub async fn plan_with(
    pool: &Pool,
    schema: &ordo_schema::Schema,
    doc: &Value,
    var: &(dyn Fn(&str) -> Option<String> + Sync),
) -> Result<GrantReport, PoolError> {
    let serving = serving(pool).await?;
    let ops = program_ops(doc);
    let mut report = check(&schema.grants, &ops, &serving, var);
    // **What this change takes from the grantees** (`plan-federation-grants.md`
    // §4; owner, 2026-11-30, ask 32): each op the serving version grants
    // that this one removes or stops granting, named with the grant and
    // its grantee, from this deployment's own grants. Warned, not
    // refused. The granter keeps no record of what a grantee calls (ask
    // 29): the grantee works out what breaks there.
    if report.refusals.is_empty() {
        // A platform op is never removed by a program: one a grant stops
        // naming is no longer granted.
        let mut kept = ops.clone();
        kept.extend(GRANTABLE_PLATFORM_OPS.iter().map(|p| p.to_string()));
        report.notes.extend(crate::peer_uses::losses(
            &report.expanded,
            &serving,
            &kept,
            var,
        ));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grants(src: &str) -> Vec<GrantDecl> {
        ordo_syntax::parse_program(src).expect("parses").grants
    }

    fn ops(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    const OPS: &[&str] = &[
        "addAdmin",
        "addNote",
        "addReaction",
        "archiveNote",
        "std.notes.get",
        "std.notes.list",
        "std.notesAccess.get",
    ];

    /// A grant marked `as itself` brings the let-in op with no line; naming
    /// it means the same; a grant without the mark, or a provider grant,
    /// never gets it unnamed (owner, 2026-12-24, ask 13).
    #[test]
    fn the_let_in_op_comes_with_as_itself_and_naming_it_means_the_same() {
        let x = |src: &str| expand(&grants(src)[0], &ops(OPS)).expect("expands");
        let implicit = x("grant v as itself {\n  addNote\n}\n");
        assert_eq!(implicit.grant.ops, ["addNote", SET_GRANTEE]);
        assert_eq!(implicit.by[SET_GRANTEE], COMES_WITH_AS_ITSELF);
        assert!(implicit.warnings.is_empty(), "{:?}", implicit.warnings);
        let named = x("grant v as itself {\n  addNote\n  std.space.setGrantee\n}\n");
        assert_eq!(named.grant.ops, implicit.grant.ops);
        assert_eq!(named.by[SET_GRANTEE], SET_GRANTEE);
        assert!(named.warnings.is_empty(), "{:?}", named.warnings);
        for src in ["grant v {\n  addNote\n}\n", "grant v {\n  *\n}\n"] {
            assert!(!x(src).grant.ops.iter().any(|o| o == SET_GRANTEE), "{src}");
        }
    }

    /// A platform op is granted by a line naming it, never by a pattern:
    /// not by `*`, and not by `*` after a `!` line naming it, which once
    /// brought it in reach of the pattern (security review, PR 192).
    #[test]
    fn a_platform_op_is_granted_only_by_a_line_naming_it() {
        let granted = |src: &str| -> Result<Vec<String>, Vec<Refusal>> {
            expand(&grants(src)[0], &ops(OPS)).map(|x| x.grant.ops)
        };
        assert!(!granted("grant v {\n  *\n}\n")
            .expect("expands")
            .contains(&PERSON_TENANTS.to_string()));
        let refused = granted("grant v {\n  !std.person.tenants\n  *\n}\n")
            .expect_err("the `!` line takes nothing away");
        assert!(
            refused
                .iter()
                .any(|r| r.class == MATCHES_NOTHING && r.text.contains("std.person.tenants")),
            "{refused:?}"
        );
        assert!(granted("grant v {\n  std.person.tenants\n}\n")
            .expect("expands")
            .contains(&PERSON_TENANTS.to_string()));
        assert!(
            !granted("grant v {\n  std.person.tenants\n  addNote\n  !std.person.tenants\n}\n")
                .expect("expands")
                .contains(&PERSON_TENANTS.to_string())
        );
    }

    /// No grant names a revert, so no grantee and no API key reaches one: a
    /// key is issued under a grant, and calls that grant's ops alone.
    #[test]
    fn no_grant_reaches_a_revert() {
        for op in ["std.deployment.planRevert", "std.deployment.revertGroup"] {
            assert!(!GRANTABLE_PLATFORM_OPS.contains(&op));
            for header in ["grant v", "grant v as itself"] {
                let src = format!("{header} {{\n  addNote\n  {op}\n}}\n");
                let e = expand(&grants(&src)[0], &ops(OPS)).expect_err("refused");
                assert!(e.iter().any(|r| r.text.contains(op)), "{e:?}");
            }
        }
    }

    #[test]
    fn last_match_wins_and_no_match_is_not_granted() {
        let g = grants("grant v {\n  /add.*/\n  !addAdmin\n  std.notes.get\n}\n");
        let x = expand(&g[0], &ops(OPS)).expect("expands");
        assert_eq!(x.grant.ops, ["addNote", "addReaction", "std.notes.get"]);
        assert_eq!(x.by["addNote"], "/add.*/");

        // Bottom overrides top: put back by a later line.
        let g = grants("grant v {\n  *\n  !/add.*/\n  addNote\n}\n");
        let x = expand(&g[0], &ops(OPS)).expect("expands");
        assert_eq!(
            x.grant.ops,
            [
                "addNote",
                "archiveNote",
                "std.notes.get",
                "std.notes.list",
                "std.notesAccess.get"
            ]
        );
        assert_eq!(x.by["archiveNote"], "*");
    }

    #[test]
    fn every_problem_is_named() {
        let g = grants("grant v {\n  /edit.*/\n  addNote\n  /add.*/\n  /(/\n  !archiveX\n}\n");
        let e = expand(&g[0], &ops(OPS)).expect_err("refused");
        let classes: Vec<&str> = e.iter().map(|r| r.class).collect();
        assert_eq!(
            classes,
            [PATTERN_INVALID, MATCHES_NOTHING, MATCHES_NOTHING],
            "{e:#?}"
        );
    }

    /// A line with no effect is a warning naming the line (owner ruling
    /// 2026-11-26, ask 4), and the grant still expands.
    #[test]
    fn a_line_that_changes_nothing_is_a_warning() {
        let g = grants("grant v {\n  !archiveNote\n  addNote\n}\n");
        let x = expand(&g[0], &ops(OPS)).expect("expands");
        assert_eq!(x.grant.ops, ["addNote"]);
        assert_eq!(x.warnings.len(), 1, "{:#?}", x.warnings);
        assert!(
            x.warnings[0].starts_with("warning     grant_line_changes_nothing")
                && x.warnings[0].contains("line 2 `!archiveNote`")
                && x.warnings[0].contains("none of the ops"),
            "{}",
            x.warnings[0]
        );

        let g = grants("grant v {\n  addNote\n  /add.*/\n}\n");
        let x = expand(&g[0], &ops(OPS)).expect("expands");
        assert_eq!(x.warnings.len(), 1, "{:#?}", x.warnings);
        assert!(
            x.warnings[0].contains("line 2 `addNote`"),
            "{}",
            x.warnings[0]
        );
        assert!(
            x.warnings[0].contains("line 3 `/add.*/`"),
            "{}",
            x.warnings[0]
        );
    }

    #[test]
    fn a_provider_must_be_the_identity_service() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        let ok = env(&[
            ("ORDO_AUTH_HOMINEM_KIND", "oidc"),
            ("ORDO_AUTH_HOMINEM_ISSUER", "https://auth.example.com/"),
            ("ORDO_IDENTITY_ORIGIN", "https://auth.example.com"),
        ]);
        assert!(provider_is_identity_service("hominem", &ok).is_ok());
        let google = env(&[("ORDO_AUTH_G_PRESET", "google")]);
        assert!(provider_is_identity_service("g", &google)
            .unwrap_err()
            .contains("outside provider"));
        let outside = env(&[
            ("ORDO_AUTH_CORP_KIND", "oidc"),
            ("ORDO_AUTH_CORP_ISSUER", "https://sso.corp.example"),
            ("ORDO_IDENTITY_ORIGIN", "https://auth.example.com"),
        ]);
        assert!(provider_is_identity_service("corp", &outside)
            .unwrap_err()
            .contains("outside OIDC provider"));
        let none = env(&[]);
        assert!(provider_is_identity_service("x", &none)
            .unwrap_err()
            .contains("ORDO_AUTH_X_KIND is unset"));
    }
}
