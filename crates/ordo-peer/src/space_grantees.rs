//! A tenant's list of the calling spaces it has let in
//! (`plan-federation-service-spaces.md` 2.1, increment I2; owner,
//! 2026-12-15, board `federation-service-calls-past-own-space` asks 1, 2
//! and 7).
//!
//! The granter keeps it: 1 table, `$spacegrantees`, in the granter
//! deployment's database, with a `space` column, as `$spaceorigins` keeps a
//! tenant's origins. Each row says that space C lets the calling space
//! `from` of the grantee `grantee` in, and whether that is on.
//!
//! - **The owner's.** `std.space.setGrantee` is owner-only
//!   (`ordo_host::platform_ops::owner_only`); `std.space.grantees` is the
//!   owner's and the managers'.
//! - **Directly, or through the grantee.** Called through a grantee, for a
//!   person, the row's grantee and `from` must be the token's: a person
//!   cannot let in a calling space other than the one they call from
//!   ([`Via`]). The granter's file opens that route with the line
//!   `std.space.setGrantee` in a grant marked `as itself`
//!   (`ordo_host::peer_door`).
//! - **Every act is recorded** ([`LET_IN`], [`TURNED_OFF`]), on the
//!   deployment's stream and mirrored to the tenant's.
//! - **The door reads it from memory** ([`LetIn`], increment I3). Each
//!   replica holds the rows that are on, read again with the memberships
//!   whenever `ordo.members` is announced and on the access refresh tick.
//!   The replica that wrote a row holds it at once.
//! - **An API key is let in the same way** (`design-public-path.md` §7, K3).
//!   Its row's grantee is the key's name and its `from` is
//!   [`CALLING_SPACE`], the same for every key.

use std::collections::BTreeSet;
use std::sync::{Arc, RwLock};

use ordo_api::{
    BoundParams, ErrorCode, ExecError, ExecResult, FieldSpec, NotSyncable, OpCost, OpKind, OpSpec,
    ParamSpec, ParamTy, RefineTier, Syncability, PLATFORM_VERSION,
};
use ordo_exec::{sql_lit, Pool, PoolError};
use serde_json::{json, Value};

use crate::grant_keys::{is_key_name, CALLING_SPACE};

/// Let a calling space in, or turn it off: `($grantee, $from, $on)`.
pub const SET_GRANTEE: &str = "std.space.setGrantee";
/// The space's list.
pub const GRANTEES: &str = "std.space.grantees";

ordo_api::op_enum! {
    /// This module's ops, in the order of [`specs`].
    enum GranteeListOp {
        Set => SET_GRANTEE,
        List => GRANTEES,
    }
}

/// The audit act for a calling space let in.
pub const LET_IN: &str = "grantee-let-in";
/// The audit act for a calling space turned off.
pub const TURNED_OFF: &str = "grantee-turned-off";

pub const DDL: &str = r#"CREATE TABLE IF NOT EXISTS "$spacegrantees" (
  "space"   text    NOT NULL,
  "grantee" text    NOT NULL,
  "from"    text    NOT NULL,
  "on"      boolean NOT NULL,
  "by"      text    NOT NULL DEFAULT '',
  "at"      bigint  NOT NULL DEFAULT 0,
  PRIMARY KEY ("space", "grantee", "from")
)"#;

/// A call made through a grantee, for a person: who the token says made
/// it. `None` is a direct call at this deployment.
#[derive(Debug, Clone, Copy)]
pub struct Via<'a> {
    /// The grantee's handle, the token's `grantee`.
    pub grantee: &'a str,
    /// The calling space, the token's `from`. `None` from an identity
    /// service older than I1.
    pub from: Option<&'a str>,
}

/// One row of a space's list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub grantee: String,
    pub from: String,
    pub on: bool,
    pub by: String,
    pub at: u64,
}

impl Row {
    fn json(&self) -> Value {
        json!({
            "grantee": self.grantee,
            "from": self.from,
            "on": self.on,
            "by": self.by,
            "at": self.at,
        })
    }
}

/// What a `setGrantee` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Let in, or turned off, now.
    Changed,
    /// Already so: nothing written, nothing recorded.
    Unchanged,
}

/// The rows that are on, held in memory by one replica: what the granter's
/// door checks a call as itself in a tenant against (I3). One per
/// deployment, shared by the door and the op that writes the list.
#[derive(Debug, Default)]
pub struct LetIn {
    held: RwLock<Held>,
    /// One read at a time, from the query to the install, so an older read
    /// never replaces a newer one.
    reading: tokio::sync::Mutex<()>,
}

#[derive(Debug, Default)]
struct Held {
    /// (space, grantee, calling space), each on.
    on: BTreeSet<(String, String, String)>,
    /// How many rows were written on this replica.
    written: u64,
}

impl LetIn {
    pub fn new() -> LetIn {
        LetIn::default()
    }

    /// Has `space` let `grantee`'s calling space `from` in, and is it on?
    pub fn admits(&self, space: &str, grantee: &str, from: &str) -> bool {
        self.held.read().expect("let-in set").on.contains(&(
            space.to_string(),
            grantee.to_string(),
            from.to_string(),
        ))
    }

    /// `space`'s rows that are on: (grantee, calling space).
    pub fn of(&self, space: &str) -> Vec<(String, String)> {
        self.held
            .read()
            .expect("let-in set")
            .on
            .iter()
            .filter(|(s, _, _)| s == space)
            .map(|(_, g, f)| (g.clone(), f.clone()))
            .collect()
    }

    /// Hold one row as written on this replica.
    fn put(&self, space: &str, grantee: &str, from: &str, on: bool) {
        let key = (space.to_string(), grantee.to_string(), from.to_string());
        let mut held = self.held.write().expect("let-in set");
        held.written += 1;
        if on {
            held.on.insert(key);
        } else {
            held.on.remove(&key);
        }
    }

    /// Read every row that is on, and hold exactly those. A deployment that
    /// never made the table holds none. A failed read keeps what is held,
    /// as a failed read of the memberships keeps them, and says so.
    pub async fn reload(&self, pool: &Pool) -> Result<usize, PoolError> {
        self.reload_from(|| {
            pool.rows(r#"SELECT "space", "grantee", "from" FROM "$spacegrantees" WHERE "on""#)
        })
        .await
    }

    /// [`LetIn::reload`], with the rows from `read`. Rows read before one was
    /// written here are older than that write, so they are read again and
    /// never installed: a row turned off does not come back
    /// (`crate::grant_keys::HeldKeys` keeps the keys the same way).
    async fn reload_from<F>(&self, read: impl Fn() -> F) -> Result<usize, PoolError>
    where
        F: std::future::Future<Output = Result<Vec<Vec<Option<String>>>, PoolError>>,
    {
        let _one = self.reading.lock().await;
        loop {
            let written = self.held.read().expect("let-in set").written;
            let rows = match read().await {
                Ok(rows) => rows,
                Err(e) if e.is_missing_table() => Vec::new(),
                Err(e) => return Err(e),
            };
            let on: BTreeSet<(String, String, String)> = rows
                .into_iter()
                .filter_map(|r| {
                    let col = |i: usize| r.get(i).cloned().flatten();
                    Some((col(0)?, col(1)?, col(2)?))
                })
                .collect();
            let n = on.len();
            let mut held = self.held.write().expect("let-in set");
            if held.written == written {
                held.on = on;
                return Ok(n);
            }
        }
    }
}

/// The list, kept in the granter deployment's database.
pub struct SpaceGrantees {
    pool: Pool,
    /// The security stream each act is recorded on. `None` in a test that
    /// wires none.
    stream: Option<Arc<ordo_secevent::Recorder>>,
    /// The door's set on this replica, told of each change at once.
    let_in: Option<Arc<LetIn>>,
}

impl SpaceGrantees {
    pub fn new(pool: Pool) -> SpaceGrantees {
        SpaceGrantees {
            pool,
            stream: None,
            let_in: None,
        }
    }

    /// Record every act on this stream.
    pub fn with_stream(mut self, stream: Arc<ordo_secevent::Recorder>) -> SpaceGrantees {
        self.stream = Some(stream);
        self
    }

    /// Tell this replica's door of each change as it is written. Other
    /// replicas read it again on `ordo.members`.
    pub fn with_let_in(mut self, let_in: Arc<LetIn>) -> SpaceGrantees {
        self.let_in = Some(let_in);
        self
    }

    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    pub async fn ensure_table(&self) -> Result<(), PoolError> {
        self.pool.rows(DDL).await.map(|_| ())
    }

    /// The rows of `space`, by grantee then calling space.
    pub async fn list(&self, space: &str) -> Result<Vec<Row>, ExecError> {
        let rows = self
            .pool
            .rows(&format!(
                r#"SELECT "grantee", "from", "on"::text, "by", "at"::text
                   FROM "$spacegrantees" WHERE "space" = {}
                   ORDER BY "grantee", "from""#,
                sql_lit(space)
            ))
            .await
            .map_err(fault)?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let col = |i: usize| r.get(i).cloned().flatten();
                Some(Row {
                    grantee: col(0)?,
                    from: col(1)?,
                    on: matches!(col(2).as_deref(), Some("true") | Some("t")),
                    by: col(3).unwrap_or_default(),
                    at: col(4).and_then(|a| a.parse().ok()).unwrap_or(0),
                })
            })
            .collect())
    }

    /// Write `row` into `space`'s list: let its calling space in, or turn
    /// it off. Turning off a calling space never let in writes nothing.
    pub async fn set(
        &self,
        space: &str,
        row: Row,
        via: Option<Via<'_>>,
    ) -> Result<(Row, Outcome), ExecError> {
        let Row {
            grantee,
            from,
            on,
            by,
            at,
        } = &row;
        let (on, at) = (*on, *at);
        let was = self
            .list(space)
            .await?
            .into_iter()
            .find(|r| &r.grantee == grantee && &r.from == from);
        match &was {
            Some(w) if w.on == on => {
                // Another replica may have written it, and this one not read
                // it yet.
                if let Some(let_in) = &self.let_in {
                    let_in.put(space, grantee, from, on);
                }
                return Ok((w.clone(), Outcome::Unchanged));
            }
            None if !on => return Ok((row, Outcome::Unchanged)),
            _ => {}
        }
        self.pool
            .rows(&format!(
                r#"INSERT INTO "$spacegrantees" ("space", "grantee", "from", "on", "by", "at")
                   VALUES ({}, {}, {}, {on}, {}, {at})
                   ON CONFLICT ("space", "grantee", "from") DO UPDATE SET
                     "on" = EXCLUDED."on", "by" = EXCLUDED."by", "at" = EXCLUDED."at""#,
                sql_lit(space),
                sql_lit(grantee),
                sql_lit(from),
                sql_lit(by),
            ))
            .await
            .map_err(fault)?;
        if let Some(let_in) = &self.let_in {
            let_in.put(space, grantee, from, on);
        }
        if let Some(stream) = &self.stream {
            ordo_signin::enrolment::record(
                stream,
                &ordo_signin::enrolment::Act {
                    act: if on { LET_IN } else { TURNED_OFF },
                    detail: format!(
                        "grantee={grantee} from={from} was={} through={}",
                        match &was {
                            Some(w) if w.on => "on",
                            Some(_) => "off",
                            None => "none",
                        },
                        via.map(|v| v.grantee).unwrap_or("this-deployment"),
                    ),
                    by: Some(by),
                    tenant: Some(space),
                    // The deployment's too: a row opens the door the
                    // deployment serves to another deployment, as a
                    // tenant's origins open it to another page.
                    deployment: true,
                    at,
                },
            );
        }
        Ok((row, Outcome::Changed))
    }

    /// Run `std.space.setGrantee` or `std.space.grantees` in `space` for
    /// `caller`, the member the door proved. `via` is the grantee and
    /// calling space a call made through a grantee carries.
    pub async fn execute(
        &self,
        op: &str,
        space: &str,
        bound: &BoundParams,
        caller: &str,
        via: Option<Via<'_>>,
        at: u64,
    ) -> Result<(ExecResult, Outcome), ExecError> {
        let op = GranteeListOp::named(op)
            .ok_or_else(|| ExecError::internal(format!("`{op}` is not a grantee list op")))?;
        match op {
            GranteeListOp::Set => {
                let p = params(bound, via)?;
                let row = Row {
                    grantee: p.grantee,
                    from: p.from,
                    on: p.on,
                    by: caller.to_string(),
                    at,
                };
                let (row, outcome) = self.set(space, row, via).await?;
                let mut out = row.json();
                out["outcome"] = json!(match outcome {
                    Outcome::Changed if p.on => "let in",
                    Outcome::Changed => "turned off",
                    Outcome::Unchanged => "unchanged",
                });
                Ok((
                    ExecResult {
                        position: None,
                        rows: vec![out],
                        next_cursor: None,
                    },
                    outcome,
                ))
            }
            GranteeListOp::List => Ok((
                ExecResult {
                    position: None,
                    rows: self.list(space).await?.iter().map(Row::json).collect(),
                    next_cursor: None,
                },
                Outcome::Unchanged,
            )),
        }
    }
}

/// `setGrantee`'s parameters, checked.
struct Params {
    grantee: String,
    from: String,
    on: bool,
}

fn params(bound: &BoundParams, via: Option<Via<'_>>) -> Result<Params, ExecError> {
    let text = |k: &str| {
        bound
            .0
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    let refuse = |m: String| ExecError::new(ErrorCode::InvalidParam, m);
    let (grantee, from) = (text("grantee"), text("from"));
    let on = bound.0.get("on").and_then(Value::as_bool).unwrap_or(false);
    if !ordo_identity::peer_token::valid_handle(&grantee) {
        return Err(refuse(format!(
            "`$grantee` `{grantee}` is not a deployment handle (lowercase letters, digits and \
             dashes). Fix: name the grantee as the identity service names it, for example \
             `viewer`"
        )));
    }
    if !ordo_identity::principal::well_formed_space(&from) {
        return Err(refuse(format!(
            "`$from` `{from}` is not a space id (letters, digits, `_` and `-`, at most {}). \
             Fix: name the calling space in the grantee deployment, for example `spc_…`",
            ordo_identity::principal::MAX_SPACE_LEN
        )));
    }
    // Such a row would admit nothing. One written before this check can still
    // be turned off.
    if on && is_key_name(&grantee) && from != CALLING_SPACE {
        return Err(refuse(format!(
            "`$grantee` `{grantee}` is an API key's name, and an API key calls from no space \
             of its own, so `$from` `{from}` would let nothing in. Fix: set `$from` to \
             `{CALLING_SPACE}`"
        )));
    }
    if let Some(v) = via {
        if grantee != v.grantee {
            return Err(refuse(format!(
                "this call came through grantee `{}`, and it may let in only its own calling \
                 spaces, not grantee `{grantee}`'s. Fix: set `$grantee` to `{}`, or let \
                 `{grantee}` in at this deployment",
                v.grantee, v.grantee
            )));
        }
        let Some(token_from) = v.from else {
            return Err(refuse(format!(
                "this call through grantee `{}` names no calling space: the identity service \
                 wrote no `from` into its token. Fix: upgrade the identity service, or let \
                 the space in at this deployment",
                v.grantee
            )));
        };
        if from != token_from {
            return Err(refuse(format!(
                "this call came from calling space `{token_from}`, and a person may let in only \
                 the space they call from, not `{from}`. Fix: set `$from` to `{token_from}`, \
                 or let `{from}` in at this deployment"
            )));
        }
    }
    Ok(Params { grantee, from, on })
}

/// Delete `space`'s rows: called when the space is erased. A deployment
/// that never made the table has none.
pub async fn forget(pool: &Pool, space: &str) -> Result<(), PoolError> {
    match pool
        .rows(&format!(
            r#"DELETE FROM "$spacegrantees" WHERE "space" = {}"#,
            sql_lit(space)
        ))
        .await
    {
        Ok(_) => Ok(()),
        Err(e) if e.is_missing_table() => Ok(()),
        Err(e) => Err(e),
    }
}

fn fault(e: PoolError) -> ExecError {
    ExecError::of_store(&e, ErrorCode::SpaceUnavailable, e.to_string())
}

/// `std.space.setGrantee` and `std.space.grantees`
/// (`plan-federation-service-spaces.md` I2).
pub fn specs() -> Vec<OpSpec> {
    let param = |name: &str, ty: ParamTy| ParamSpec {
        name: name.to_string(),
        ty,
        required: true,
        bounds: None,
    };
    let base = |name: &str, kind: OpKind, params: Vec<ParamSpec>, fields: &[&str]| OpSpec {
        name: name.to_string(),
        version_hash: PLATFORM_VERSION.to_string(),
        kind,
        params,
        output_fields: fields.iter().map(|f| FieldSpec::new(*f)).collect(),
        live_capable: false,
        reads_external: false,
        sync: Syncability::NotSyncable(match kind {
            OpKind::Read => NotSyncable::NoAnchor,
            _ => NotSyncable::NotARead,
        }),
        requires_idempotency_key: false,
        public: Default::default(),
        refinable: RefineTier::None,
        aggregate_only: false,
        mode_label: None,
        cost: OpCost::default(),
    };
    GranteeListOp::ALL
        .into_iter()
        .map(|op| match op {
            GranteeListOp::Set => base(
                op.name(),
                OpKind::Write,
                vec![
                    param("grantee", ParamTy::Text { max_len: Some(63) }),
                    param(
                        "from",
                        ParamTy::Text {
                            max_len: Some(ordo_identity::principal::MAX_SPACE_LEN as u32),
                        },
                    ),
                    param("on", ParamTy::Bool),
                ],
                &["grantee", "from", "on", "by", "at", "outcome"],
            ),
            GranteeListOp::List => base(
                op.name(),
                OpKind::Read,
                Vec::new(),
                &["grantee", "from", "on", "by", "at"],
            ),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bound(grantee: &str, from: &str) -> BoundParams {
        BoundParams(
            json!({ "grantee": grantee, "from": from, "on": true })
                .as_object()
                .unwrap()
                .clone(),
        )
    }

    fn refused(b: &BoundParams, via: Option<Via<'_>>) -> String {
        match params(b, via) {
            Ok(_) => panic!("taken"),
            Err(e) => e.message,
        }
    }

    #[test]
    fn a_direct_call_checks_the_shape_of_each_name() {
        assert!(params(&bound("viewer", "spc_x"), None).is_ok());
        assert!(refused(&bound("Not A Handle", "spc_x"), None).contains("`$grantee`"));
        assert!(refused(&bound("viewer", "spc x;"), None).contains("`$from`"));
        assert!(refused(&bound("viewer", ""), None).contains("`$from`"));
    }

    #[test]
    fn an_api_key_is_let_in_from_its_one_calling_space() {
        assert!(params(&bound("key-billing", CALLING_SPACE), None).is_ok());
        let why = refused(&bound("key-billing", "spc_x"), None);
        assert!(why.contains("set `$from` to `key`"), "{why}");
        // A row of the wrong shape can still be turned off.
        let mut off = bound("key-billing", "spc_x");
        off.0.insert("on".into(), json!(false));
        assert!(params(&off, None).is_ok());
    }

    #[tokio::test]
    async fn rows_read_before_one_was_turned_off_here_are_read_again() {
        let let_in = LetIn::new();
        let_in.put("spc_a", "key-a", CALLING_SPACE, true);
        let reads = std::cell::Cell::new(0);
        let n = let_in
            .reload_from(|| {
                reads.set(reads.get() + 1);
                // Turned off here while the first read was on its way.
                let rows = if reads.get() == 1 {
                    let_in.put("spc_a", "key-a", CALLING_SPACE, false);
                    vec![["spc_a", "key-a", CALLING_SPACE]
                        .map(|c| Some(c.to_string()))
                        .to_vec()]
                } else {
                    Vec::new()
                };
                async move { Ok(rows) }
            })
            .await
            .expect("read");
        assert_eq!((n, reads.get()), (0, 2), "the older rows are read again");
        assert!(!let_in.admits("spc_a", "key-a", CALLING_SPACE));
    }

    #[test]
    fn through_a_grantee_the_row_is_the_tokens() {
        let via = Some(Via {
            grantee: "viewer",
            from: Some("spc_x"),
        });
        assert!(params(&bound("viewer", "spc_x"), via).is_ok());
        let why = refused(&bound("viewer", "spc_y"), via);
        assert!(why.contains("set `$from` to `spc_x`"), "{why}");
        let why = refused(&bound("billing", "spc_x"), via);
        assert!(why.contains("set `$grantee` to `viewer`"), "{why}");
        let none = Some(Via {
            grantee: "viewer",
            from: None,
        });
        let why = refused(&bound("viewer", "spc_x"), none);
        assert!(why.contains("upgrade the identity service"), "{why}");
    }
}
