//! The grantee's peer reads through the granter's door
//! (`plan-federation-grants.md` §4, step G5): [`ordo_exec::peer_reads`]'s
//! [`PeerFetch`] over the one client, [`crate::peer_client`].
//!
//! Each fetch is one call to the granter's `std.<entity>.list` with a
//! `$refine`, made for the person this read is for, or as this deployment
//! itself when nobody is signed in:
//!
//! - **For a person**, the call carries a token the identity service
//!   exchanged for this deployment's own session statement about them
//!   ([`Acting::ForPerson`]): their `sub` at the service, from their
//!   sign-in link here (`oidc:<connection>:<sub>`, the connection whose
//!   issuer is the service). The granter applies its own rules for them.
//!   It holds as long as they are a member here, past their 10-minute ID
//!   token. A person signed in here some other way has no `sub` there, and
//!   the read is refused naming the connection.
//! - **As itself**, the granter's grant must be marked `as itself`.
//!
//! **Which space at the granter.** The one the app named for this peer on
//! the call being served (`$peerSpace`, [`Fetch::space`]), or else the
//! default, `ORDO_PEER_<NAME>_SPACE` (owner, 2026-12-06, asks 34 and 35).
//! Permission is never space to space: the granter checks the token, its
//! grant, and that space's own rules for the person, as for a direct call.
//! A call as itself reaches only the default, and naming another is
//! refused by name, with 1 exception: a routine's `each` row may name its
//! tenant at the peer (`peer <name> at <field>`, [`Fetch::routine`]; owner,
//! 2026-12-22, asks 9 and 10). The granter then decides whether that
//! tenant let this calling space in. A person refused a named space hears
//! the granter's answer for a stranger, with the fix.
//!
//! Failures keep their [`PeerClientError`] and answer by what a caller can
//! do: a granter that is down, slow (`ORDO_PEER_TIMEOUT_SECS`) or busy is
//! `peer_unavailable`; a refusal, or a setting to fix, is `peer_refused`,
//! with the granter's own words.
//!
//! Every call passes on the chain of the call being served (step G5b):
//! the service writes it into the token with this deployment last, and a
//! granter already on it refuses the call by name at once. Without it 2
//! deployments whose guards read each other would call each other until
//! `ORDO_PEER_TIMEOUT_SECS`.
//!
//! **The calling space.** Every call names the space here it is made from
//! ([`Fetch::from_space`], the executor's own space), and the identity
//! service writes it into the token as `from`
//! (`plan-federation-service-spaces.md` I1). App code cannot set it: it is
//! no parameter or header of the request. The granter reads it and, for
//! now, does nothing with it.
//!
//! Tokens are held for no longer than one fetch: nothing here outlives the
//! call. So a token minted for one calling space is never used for another;
//! a cache added later must be keyed by the calling space too.

use std::sync::Arc;

use ordo_api::{ErrorCode, ExecError};
use ordo_exec::peer_reads::{Fetch, PeerFetch, PeerReadFail};
use ordo_exec::Pool;
use serde_json::{json, Map, Value};

use crate::grantee_grants::SET_GRANTEE;
use crate::peer_client::{Acting, Action, Method, PeerClient, PeerClientError, Settings};

/// `ORDO_PEER_READ_MAX_ROWS`: the most rows one read takes from a granter
/// when nothing bounds it in one answer. Past it the read is refused,
/// naming the setting.
pub const MAX_ROWS_ENV: &str = "ORDO_PEER_READ_MAX_ROWS";
/// [`MAX_ROWS_ENV`]'s default.
pub const DEFAULT_MAX_ROWS: usize = 1000;
/// `ORDO_PEER_BATCH_KEYS`: the most refs one batched join call carries.
/// The granter's `ORDO_REFINE_MAX_IN_VALUES` and `ORDO_REFINE_MAX_LIMIT`
/// must be at least this.
pub const BATCH_KEYS_ENV: &str = "ORDO_PEER_BATCH_KEYS";
/// [`BATCH_KEYS_ENV`]'s default: the granter's defaults.
pub const DEFAULT_BATCH_KEYS: usize = 200;
/// [`MAX_ROWS_ENV`], declared.
pub const MAX_ROWS: ordo_env::Number =
    ordo_env::Number::new(MAX_ROWS_ENV, ordo_env::Unit::Count, DEFAULT_MAX_ROWS as u64).at_least(1);
/// [`BATCH_KEYS_ENV`], declared.
pub const BATCH_KEYS: ordo_env::Number = ordo_env::Number::new(
    BATCH_KEYS_ENV,
    ordo_env::Unit::Count,
    DEFAULT_BATCH_KEYS as u64,
)
.at_least(1);
/// The most pages in a row a whole read takes that add no row and still
/// carry `next`. The granter's own pages carry `next` only when full, so a
/// correct granter never reaches 1; 3 leaves room for a platform op that
/// filters after it pages. Past it the read is refused: a granter that
/// answered empty pages with a `next` each would keep this deployment
/// reading for ever, since no row ever reaches [`MAX_ROWS_ENV`].
pub const MAX_EMPTY_PAGES: usize = 3;

/// [`PeerFetch`] over the one client.
pub struct DoorReads {
    client: Arc<PeerClient>,
    var: Settings,
    /// The deployment's own database, where the sign-in links
    /// (`$authenticator`) are. A tenant kept in a database of its own has
    /// its members there and its people's links here (step G7).
    directory: Option<Pool>,
}

impl DoorReads {
    pub fn new(client: Arc<PeerClient>, var: Settings) -> DoorReads {
        DoorReads {
            client,
            var,
            directory: None,
        }
    }

    /// Read sign-in links from `pool`, the deployment's own database,
    /// whatever database the read's tenant is in. Without it they are read
    /// from the tenant's database.
    pub fn with_directory(mut self, pool: Pool) -> DoorReads {
        self.directory = Some(pool);
        self
    }

    /// A declared number over this client's settings, checked at boot.
    fn number(&self, n: ordo_env::Number) -> usize {
        n.from_raw((self.var)(n.name).as_deref())
            .unwrap_or(n.default()) as usize
    }

    /// The person's id at the identity service, from their sign-in link
    /// here through the connection to the service.
    async fn subject(&self, pool: &Pool, member: &str) -> Result<String, PeerReadFail> {
        // The member, in the tenant's database; their links, in the
        // deployment's own. 2 reads, since the 2 may be 2 databases.
        let principal = pool
            .rows(&format!(
                "SELECT \"principal\" FROM \"members\" WHERE \"id\" = {} \
                 AND \"kind\" = 'principal'",
                ordo_exec::sql_lit(member),
            ))
            .await
            .map_err(busy)?
            .into_iter()
            .find_map(|r| r.into_iter().next().flatten());
        self.subject_of(pool, principal).await
    }

    /// [`Self::subject`] for a person already known by their principal:
    /// their links are read from the directory, or from `pool` with none.
    async fn subject_of(
        &self,
        pool: &Pool,
        principal: Option<String>,
    ) -> Result<String, PeerReadFail> {
        let settings =
            crate::peer_settings::PeerSettings::from_vars(&*self.var).map_err(|why| {
                // The caller is a person of a tenant; what to set is the
                // deployment owner's, in their log.
                eprintln!("ordo: a call to another deployment for a person was refused: {why}");
                PeerReadFail::refused(
                    "a peer read for a person needs this deployment's sign-in connection to \
                     Ordo's identity service, and it has none",
                )
            })?;
        let prefix = format!("oidc:{}:", settings.connection);
        let rows = match &principal {
            None => Vec::new(),
            Some(p) => self
                .directory
                .as_ref()
                .unwrap_or(pool)
                .rows(&format!(
                    "SELECT \"authenticator\" FROM \"$authenticator\" \
                     WHERE \"principal\" = {} AND \"retired_case\" = '' \
                     AND left(\"authenticator\", {}) = {} \
                     ORDER BY \"authenticator\" LIMIT 2",
                    ordo_exec::sql_lit(p),
                    prefix.chars().count(),
                    ordo_exec::sql_lit(&prefix),
                ))
                .await
                .map_err(busy)?,
        };
        let subs: Vec<String> = rows
            .into_iter()
            .filter_map(|r| r.into_iter().next().flatten())
            .filter_map(|a| a.strip_prefix(&prefix).map(str::to_string))
            .collect();
        match subs.as_slice() {
            [one] => Ok(one.clone()),
            [] => Err(PeerReadFail::refused(format!(
                "this person has no sign-in here through `{}`, Ordo's identity service, so \
                 another deployment cannot know them. Fix: sign in through `{}` once",
                settings.connection, settings.connection
            ))),
            _ => Err(PeerReadFail::refused(format!(
                "this person has 2 sign-ins here through `{}`, so they are 2 people at the \
                 identity service. Fix: retire one of them",
                settings.connection
            ))),
        }
    }

    /// `std.peer.setGrantee`, the grantee's half of letting a calling space
    /// in (`plan-federation-service-spaces.md` I5): 1 call to the granter's
    /// `std.space.setGrantee`, for the person with `principal`, in the
    /// granter's space `space`, from `from`, the space here the person is
    /// in. The granter checks the person is an owner of `space`, and takes
    /// the grantee and the calling space from the token. Nothing is stored
    /// here. A refusal is the granter's, as the one [`PeerClientError`].
    pub async fn set_grantee(
        &self,
        directory: &Pool,
        principal: &str,
        from: &str,
        peer: &str,
        space: &str,
        on: bool,
    ) -> Result<Value, ExecError> {
        let sub = self
            .subject_of(directory, Some(principal.to_string()))
            .await
            .map_err(|e| {
                let why = crate::peer_settings::PeerSettings::from_vars(&*self.var).err();
                let refused = ExecError::new(
                    if e.code == PeerReadFail::UNAVAILABLE {
                        ErrorCode::ServerBusy
                    } else {
                        ErrorCode::ApplyRefused
                    },
                    e.message,
                );
                match why {
                    Some(why) => refused.with_deployment_note(why),
                    None => refused,
                }
            })?;
        let mut granter = self.client.granter(peer).map_err(|e| e.to_caller_error())?;
        granter.space = space.to_string();
        let token = self
            .client
            .token_from(
                &granter.handle,
                Acting::ForPerson { subject: &sub },
                &[],
                from,
            )
            .await
            .map_err(|e| e.to_caller_error())?;
        let grantee = self.client.handle().unwrap_or_default().to_string();
        let params = json!({ "grantee": grantee, "from": from, "on": on });
        self.client
            .call_with(&granter, &token, SET_GRANTEE, Method::Write, &params)
            .await
            .map_err(|e| e.to_caller_error())
    }
}

/// The database's own words stay in the log: this message goes to whoever
/// called the op that read through the peer.
fn busy(e: ordo_exec::PoolError) -> PeerReadFail {
    eprintln!("peer: reading who the caller is at the identity service: {e}");
    PeerReadFail {
        code: if e.is_busy() {
            "server_busy"
        } else {
            PeerReadFail::UNAVAILABLE
        },
        message: "who the caller is at the identity service could not be read; try again".into(),
    }
}

fn fail(e: PeerClientError) -> PeerReadFail {
    PeerReadFail {
        code: match e.action() {
            Action::Retry => PeerReadFail::UNAVAILABLE,
            Action::Refuse | Action::FixInput => PeerReadFail::REFUSED,
        },
        message: e.told_to_caller(),
    }
}

/// A refusal of a read made in a space the app named at the granter: the
/// granter's own answer, with what a caller can do. The granter answers a
/// person who is not a member of that space as it answers a stranger, and
/// so does this: whether the space exists is not said.
fn in_named_space(
    mut out: PeerReadFail,
    e: &PeerClientError,
    peer: &str,
    named: Option<&str>,
) -> PeerReadFail {
    let denied = matches!(
        e,
        PeerClientError::GranterRefused { status: 403, code, .. }
            if code == ordo_api::ErrorCode::AccessDenied.as_str()
    );
    if let (true, Some(space)) = (denied, named) {
        out.message = format!(
            "{}. This read was made in space `{space}` at peer `{peer}`, named in \
             `$peerSpace`. Fix: name a space there this person is a member of \
             (`std.person.tenants` through `peer {peer}` lists them), or name none for \
             `{peer}` to read its default space",
            out.message
        );
    }
    out
}

/// A refusal of a routine's read made in the tenant its row named at the
/// granter (`each -> peer <name> at <field>`): the granter's one answer
/// for a tenant that did not let this calling space in, turned it off, or
/// does not exist (`tenant_not_let_in`), with the fix. None of the 3 is
/// told apart here either. It keeps its own code, so the run skips the row
/// (owner, 2026-12-24); any other refusal is of the call as written.
fn in_row_space(
    mut out: PeerReadFail,
    e: &PeerClientError,
    peer: &str,
    named: Option<&str>,
    from: &str,
) -> PeerReadFail {
    let not_let_in = matches!(
        e,
        PeerClientError::GranterRefused { status: 403, code, .. }
            if code == ordo_api::ErrorCode::TenantNotLetIn.as_str()
    );
    if let (true, Some(space)) = (not_let_in, named) {
        out.code = PeerReadFail::TENANT_NOT_LET_IN;
        out.message = format!(
            "{}. This routine's read was made in tenant `{space}` at peer `{peer}`, named by \
             its row (`peer {peer} at …`), from calling space `{from}`. Fix: an owner of that \
             tenant lets `{from}` in (`std.peer.setGrantee`, or at that deployment), or the \
             row holds the id of a tenant that did",
            out.message
        );
    }
    out
}

#[async_trait::async_trait]
impl PeerFetch for DoorReads {
    async fn fetch(
        &self,
        pool: &Pool,
        caller: Option<&str>,
        chain: &[String],
        f: &Fetch,
    ) -> Result<Vec<Map<String, Value>>, PeerReadFail> {
        let subject = match caller {
            Some(member) => Some(self.subject(pool, member).await?),
            None => None,
        };
        let acting = match &subject {
            Some(s) => Acting::ForPerson { subject: s },
            None => Acting::AsItself,
        };
        let mut granter = self.client.granter(&f.peer).map_err(fail)?;
        // The space the app named at the granter (`$peerSpace`). The granter
        // decides whether the person may read it; this only carries it.
        let named = f.space.as_ref().filter(|s| **s != granter.space).cloned();
        if let Some(space) = &named {
            // A routine's `each` row may name its tenant at the peer
            // (`peer <name> at <field>`, owner 2026-12-22, ask 9): the
            // granter then decides whether that tenant let this calling
            // space in. No other call as itself names a space.
            if subject.is_none() && !f.routine {
                return Err(PeerReadFail::refused(format!(
                    "this call names space `{space}` at peer `{}`, and nobody is signed in, so \
                     it would be made as this deployment itself, which reaches only that \
                     deployment's own space (the setting {}). Fix: sign in, so the read is \
                     made on behalf of a person, or name no space for `{}` in `$peerSpace`",
                    f.peer,
                    crate::peer_client::space_env(&f.peer),
                    f.peer
                )));
            }
            granter.space = space.clone();
        }
        // The calling space: the space this deployment runs the read in,
        // set by the executor, never by the request (I1). The token minted
        // here serves this fetch only.
        let token = self
            .client
            .token_from(&granter.handle, acting, chain, &f.from_space)
            .await
            .map_err(fail)?;
        let op = f.op.clone();
        let max = self.number(MAX_ROWS);
        // A grantable platform op takes no refinement: it is read whole, and
        // the read here applies its conditions to the answer.
        let mut params = if crate::grantee_grants::takes_refinement(&op) {
            json!({ "$refine": f.refine().to_string() })
        } else {
            json!({})
        };
        // With no refinement sent, nothing bounds the granter's answer to
        // what this read needs, so every page is read: one page would be
        // the granter's first rows, not the read's.
        let whole = f.whole || !crate::grantee_grants::takes_refinement(&op);
        let mut rows: Vec<Map<String, Value>> = Vec::new();
        let mut empty_pages = 0;
        loop {
            let answer = self
                .client
                .call_with(&granter, &token, &op, Method::Read, &params)
                .await
                .map_err(|e| match subject {
                    // The tenant the row named, even the default's id.
                    None if f.routine => in_row_space(
                        fail(e.clone()),
                        &e,
                        &f.peer,
                        f.space.as_deref(),
                        &f.from_space,
                    ),
                    _ => in_named_space(fail(e.clone()), &e, &f.peer, named.as_deref()),
                })?;
            let before = rows.len();
            rows.extend(
                answer["rows"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|r| r.as_object().cloned()),
            );
            let next = answer["next"].as_str().map(str::to_string);
            match next {
                Some(n) if whole => {
                    if rows.len() >= max {
                        return Err(PeerReadFail::refused(format!(
                            "this read takes more than {max} rows from `{op}` of peer `{}`, and \
                             nothing in it can be sent to the granter to narrow them. Fix: add \
                             a condition on the peer's own fields or a `take`, or raise \
                             {MAX_ROWS_ENV} (default {DEFAULT_MAX_ROWS})",
                            f.peer
                        )));
                    }
                    empty_pages = if rows.len() == before {
                        empty_pages + 1
                    } else {
                        0
                    };
                    if empty_pages >= MAX_EMPTY_PAGES {
                        return Err(PeerReadFail::refused(format!(
                            "peer `{}` answered {MAX_EMPTY_PAGES} pages of `{op}` in a row \
                             with no rows and a next page each, so this read cannot end. Fix: \
                             the granter's deployment owner must fix the paging of `{op}`; \
                             retrying will not help",
                            f.peer
                        )));
                    }
                    params["$page"] = Value::String(n);
                }
                _ => break,
            }
        }
        Ok(rows)
    }

    fn batch_keys(&self) -> usize {
        self.number(BATCH_KEYS)
    }
}
