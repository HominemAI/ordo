//! Boot reconcile, the census, key custody, and the refusals a failed
//! database connection gives.

use crate::settings_needed as needed;
use std::sync::Arc;

use ordo_crypto::{KeyProvider, SpaceId};
use ordo_exec::{Pool, PoolConfig, PoolError};

use crate::metrics::Metrics;

use super::config::{required, BlobRouting, BootRefusal, CustodyChoice, RuntimeConfig};
use super::credentials::buckets_wired;

/// **What a deployment repaired by hand finds when it comes back up**
/// (17aa, and the owner's *"there must be some reconciliation process on
/// startup if it was broken and needed manual intervention to fix"*).
///
/// Every space this boot holds a name for — the system space, whose id is a
/// constant compiled into the binary, and `ORDO_SPACE` — has its chain read
/// and compared against the control database's witness. Attached spaces are
/// not enumerated here and do not need to be: they are reconciled by the
/// first request that names one, through the same function, and a space no
/// request ever names has nothing to hold open.
///
/// # What it settles on its own
///
/// One thing: a difference somebody already wrote down. A chain that
/// contradicts a recorded head, where a restore marker attests the
/// difference and the chain reaches that marker, is `Explained` and the
/// space serves. That is reconciliation completing the loop a recorded
/// restore opened, and it is the reason recording one through the door
/// works: the marker written into a running deployment is the marker the
/// next boot reads.
///
/// # What it will not do
///
/// It will not write a marker, infer one, or decide that a rewind looks
/// plausible enough to serve. **Silently accepting a rewound chain because
/// it looks reasonable is the act the whole restore mechanism exists to
/// prevent**, and a reconciliation that did it would make every guarantee
/// below it decorative. So an unexplained rewind holds the space closed and
/// names the two lawful remedies, and a continuity read that *errors* holds
/// it closed too, because "I could not check" is not "it checks out".
///
/// It also repairs nothing in the database. Missing rows stay missing,
/// custody it cannot open stays unopened, and a half-applied schema stays
/// half-applied. The operator's acts are the operator's; this reads, says
/// what it found, and decides which spaces serve.
///
/// Returns one line per space, for the startup report and for the startup
/// report only — the refusals themselves live in the resolver's quarantine
/// register, which `/health/ready` reads for as long as the process runs.
pub(super) async fn reconcile_at_boot(
    spaces: &Arc<crate::spaces::Spaces>,
    home: &str,
) -> Vec<(String, crate::spaces::Reconciled)> {
    let mut names = vec![crate::provision::SYSTEM_SPACE.to_string()];
    if home != crate::provision::SYSTEM_SPACE {
        names.push(home.to_string());
    }
    let mut out = Vec::new();
    for name in names {
        let verdict = spaces.reconcile(&name).await;
        out.push((name, verdict));
    }
    out
}

/// The features that are off, and the variable that would turn each on.
///
/// A feature that is off and unmentioned is a feature an operator believes
/// is on. This is `/health/deep`'s `wired: false` posture moved to the
/// moment somebody is looking.
pub(super) fn census(cfg: &RuntimeConfig) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if cfg.checkpoint.is_none() {
        out.push(("checkpoint".into(), "ORDO_CHECKPOINT_KEY is not set".into()));
        out.push(("attest".into(), "ORDO_CHECKPOINT_KEY is not set".into()));
        out.push((
            "std.space.attestTo, std.space.chainProof".into(),
            "ORDO_CHECKPOINT_KEY is not set".into(),
        ));
    }
    if cfg.exit_bundles.is_none() {
        out.push((
            "std.space.export, std.space.delete".into(),
            "ORDO_EXIT_BUNDLE_DIR is not set".into(),
        ));
    }
    // Its own line rather than the one above, because the two directories
    // answer different questions and a deployment can legitimately serve
    // one and not the other: a hosted tenant is meant to be able to leave
    // long before an operator is willing to let anyone stage bytes on the
    // deployment's disk.
    if cfg.import_bundles.is_none() {
        out.push((
            "std.space.import".into(),
            "ORDO_IMPORT_BUNDLE_DIR is not set, so a bundle has nowhere to be staged".into(),
        ));
    }
    // Registered from U6 on a node that honours an attachment, so this
    // line is now about the nodes that do not — and it names which part of
    // `buckets_wired` is missing, because "the op is off" with no reason is
    // what sends an operator to read the source.
    if !buckets_wired(cfg) {
        out.push((
            "std.space.attachBucket".into(),
            if !matches!(cfg.blob_routing, BlobRouting::Attached) {
                "ORDO_BLOB_ROUTING is `single`: every space resolves to the one \
                 ORDO_BLOB_STORE, so an attachment would be recorded and never honoured"
                    .to_string()
            } else if cfg.blob.is_none() {
                "ORDO_BLOB_STORE is not set: there would be no store for a space with no \
                 attachment to resolve to"
                    .to_string()
            } else {
                "ORDO_TENANT_CREDENTIALS installs no credential, so no attachment could \
                 name material this node holds"
                    .to_string()
            },
        ));
    }
    if !cfg.security_checkpoint {
        out.push((
            "secevent.retain".into(),
            "there is no security checkpoint key: ORDO_SECURITY_CHECKPOINT_KEY does not parse, \
             or the one made at first boot could not be opened (see the boot log)"
                .into(),
        ));
        // Its own line, because the consequence is not the retention one. No
        // retention means the stream grows; no checkpoint means nothing signs
        // the head, so `ordo verify` cannot tell whether entries were removed
        // from the END of a stream — the one property a chain walk cannot
        // establish on its own.
        out.push((
            "secevent.checkpoint".into(),
            "there is no security checkpoint key (ORDO_SECURITY_CHECKPOINT_KEY, see the boot \
             log), so nothing signs the head of any \
             security stream and entries removed from the END of one are undetectable"
                .into(),
        ));
    }
    if cfg.auth.is_none() {
        out.push((
            "std.space.share".into(),
            "ORDO_AUTH_METHODS is not set: a share is redeemed by a person signing in".into(),
        ));
    }
    match &cfg.auth {
        None => out.push((
            "/auth/begin, /auth/complete, /auth/logout, /auth/refresh".into(),
            "ORDO_AUTH_METHODS is not set: this deployment verifies tokens it cannot issue".into(),
        )),
        // Configured, and still owed. Passkey sign-in, registration,
        // enrolment, recovery and the second factor are served (2026-09-29);
        // what is not is the outside providers and emailed codes of
        // plan-auth-federated.md, and the census says so rather than a user.
        Some(_) => {
            out.push((
                "SAML sign-in".into(),
                "not built: OAuth2 connections (Discord, GitHub), OIDC connections (Google, \
                 Microsoft, any issuer with discovery) and emailed codes are served; SAML is \
                 plan-auth-federated.md L2 and L3"
                    .into(),
            ));
        }
    }
    out
}

/// Wrap the custody [`build_custody`] returned in the metering decorator,
/// with the deployment's security stream attached.
///
/// The one place the runtime meters custody. `assemble_program` calls it
/// before any component takes a copy of the keys, so the executor, the
/// replay cache, the workers, the blob pipeline, the share links and every
/// later deploy hold the same metered handle. A provider wrapped twice
/// would count and record each release twice, which is why this is a
/// function with one caller rather than a pattern repeated at each holder.
pub(super) fn meter_custody(
    keys: Arc<dyn KeyProvider>,
    metrics: &Arc<Metrics>,
    recorder: &Arc<ordo_secevent::Recorder>,
) -> Arc<dyn KeyProvider> {
    Arc::new(crate::metrics::MeteredKeys::new(keys, metrics.clone()).with_stream(recorder.clone()))
}

/// `local` over the Postgres wrapped-key store; `test` over the constant.
///
/// **A tenant is never provisioned as a boot side effect.**
/// `LocalKeyProvider::release` refuses an unknown space rather than
/// silently creating keys, so a typo cannot mint a tenant, and a binary
/// that provisioned whatever `ORDO_SPACE` said would turn a typo into a
/// brand-new tenant with brand-new keys, serving an empty space that looks
/// perfectly healthy. So an unknown tenant is a refusal with the command
/// that fixes it ([`BootRefusal::UnprovisionedTenant`]).
///
/// # The one space that is created here, and how it is told apart
///
/// [`crate::provision::SYSTEM_SPACE`] is the platform's own home
/// (checklist 17v). Its custody is minted on the way up, unconditionally
/// and idempotently, because a deployment without it has nowhere to keep
/// what it knows about itself and cannot be told to create it later by a
/// command nobody has run yet.
///
/// The two cases are told apart by **where the name came from**: the
/// system space's id is a constant compiled into this binary
/// ([`ordo_exec::erase::SYSTEM_SPACE`], which is also what
/// `ordo_exec::erase::is_system_space` refuses to erase), read from no
/// input at all, while
/// a tenant's id arrives in `ORDO_SPACE`, in a request header, or on an
/// operator's command line. So the space this function creates unasked is
/// the one whose name it was holding before the process started, and no
/// value an operator can mistype reaches it. A typo in `ORDO_SPACE` still
/// refuses, which is the property the old rule existed for.
///
/// **What the first boot fixes about the master key.** Custody minted here
/// is wrapped under whatever master this boot opened. If that master was
/// wrong, the blind-index probe below refuses (for the deployment's own
/// space) and `ordo keys rewrap-master` is the way back; a first boot under
/// a mistyped master is a deployment whose system space is wrapped under it,
/// and the remedy is the same rewrap.
pub(super) fn build_custody(
    cfg: &RuntimeConfig,
    store_pool: Pool,
) -> Result<Arc<dyn KeyProvider>, BootRefusal> {
    let fresh = freshness()?;
    open_custody(
        &cfg.custody,
        &cfg.space,
        || ordo_exec::keystore::PgKeyStore::open_on(store_pool, fresh),
        true,
    )
}

/// How often the keys are read again and how old they may grow, as set.
fn freshness() -> Result<ordo_exec::keystore::Freshness, BootRefusal> {
    ordo_exec::keystore::Freshness::from_settings().map_err(|detail| BootRefusal::Invalid {
        var: ordo_exec::settings::KEYS_MAX_AGE.name,
        detail,
    })
}

/// Custody as the boot reads it, for a command that acts on the database
/// with no host up (`ordo apply --direct`): the same settings
/// (`ORDO_KEY_PROVIDER` and what each provider reads), the same master
/// check, over a key store that dials `store` itself. It mints nothing:
/// the system space is the boot's to create, and a space with no custody is
/// refused naming `ordo keys init`. The command may run for hours, so it
/// follows a rotation as a server does.
pub fn direct_custody(
    space: &SpaceId,
    store: PoolConfig,
) -> Result<Arc<dyn KeyProvider>, BootRefusal> {
    let (choice, _) = custody_from_env()?;
    let fresh = freshness()?;
    open_custody(
        &choice,
        space,
        || ordo_exec::keystore::PgKeyStore::open_fresh(store, fresh),
        false,
    )
}

/// The one way custody is opened. `boot` creates the system space and
/// probes it, as a starting deployment does; without it only `space` is
/// probed and must already have custody.
fn open_custody(
    choice: &CustodyChoice,
    space: &SpaceId,
    store: impl FnOnce() -> Result<ordo_exec::keystore::PgKeyStore, ordo_crypto::KeyError>,
    boot: bool,
) -> Result<Arc<dyn KeyProvider>, BootRefusal> {
    let Some(source) = choice.source() else {
        return Ok(Arc::new(ordo_crypto::TestProvider::with_space(&space.0)));
    };
    let master = source.open().map_err(BootRefusal::Custody)?;
    let store = store().map_err(BootRefusal::Custody)?;

    // `plan-production-ops.md` R1b: `$keycustody` holds wrapped keys, never
    // the master — that is what makes the table safe to sit inside the
    // deployment's own backup. A row whose `wrapped` bytes equal the master
    // itself, or the key `derive_from_secret` would produce from it, is
    // that misconfiguration landing anyway, and the boot refuses rather
    // than serving under a master a copy of the database already contains.
    if store.holds_bytes(&master)
        || store.holds_bytes(&ordo_crypto::master::derive_from_secret(&master))
    {
        return Err(BootRefusal::Custody(ordo_crypto::KeyError::refused(
            "the master key is stored inside `$keycustody` — wrapped keys belong in the \
             backup, the master does not\n  remedy: remove the offending row, then rotate the \
             master with `ordo keys rewrap-master`",
        )));
    }

    // `from_master`, never `new`: the source returns the master itself, and
    // `new` would hash it again into a provider that opens nothing.
    let provider = ordo_crypto::LocalKeyProvider::from_master(master, Box::new(store));

    // The platform's own home, before the check below, so that a deployment
    // whose `ORDO_SPACE` *is* the system space comes up on an empty
    // database. Idempotent: a space that already has an SMK keeps the one
    // it has.
    if boot {
        provider
            .create_space(&ordo_crypto::SpaceId(
                crate::provision::SYSTEM_SPACE.to_string(),
            ))
            .map_err(BootRefusal::Custody)?;
    } else if provider.current_epoch(space).is_err() {
        return Err(BootRefusal::Custody(ordo_crypto::KeyError::refused(
            format!(
                "no custody for space `{0}` (ORDO_SPACE). Fix: run `ordo keys init --direct \
             --space {0} --as <who>`, or boot the deployment once",
                space.0
            ),
        )));
    }

    // **A tenant with no custody no longer stops the boot** (17ac). It was
    // the last refusal of the shape 17aa removed everywhere else: one
    // space's state deciding whether a whole deployment starts. The
    // deployment comes up, `reconcile_at_boot` finds the space has no
    // custody, it is quarantined with the remedy as its reason, and
    // `/health/ready` names it. Every other tenant and the control plane
    // serve throughout.
    //
    // The property the refusal was protecting is untouched and was never
    // the refusal's to hold: `current_epoch` reads and never creates, so a
    // typo in `ORDO_SPACE` still mints nothing for the name that was
    // mistyped.
    // …**and this master must be the one that wrapped it.** `current_epoch`
    // above is a presence check — it takes the maximum epoch of the store's
    // DEK rows and unwraps nothing — so a mistyped `ORDO_MASTER_KEY` or the
    // wrong passphrase file passes it and fails at the first sealed read,
    // after the load balancer has already sent traffic. `blind_index`
    // derives the index key from the space's SMK, so it unwraps; it takes
    // no lease and the reserved entity/field names address nothing.
    //
    // **The system space is always probed**, and that is new with 17ac. It
    // was created unconditionally a few lines above, so it always has
    // custody, which makes it the one space a deployment can always ask
    // this of. Probing only `ORDO_SPACE` meant a deployment whose tenant
    // was not provisioned yet never checked its master key at all, and
    // that is now the ordinary first-boot state rather than an error.
    let system = ordo_crypto::SpaceId(crate::provision::SYSTEM_SPACE.to_string());
    let mut probes = if boot {
        vec![system.clone()]
    } else {
        Vec::new()
    };
    // The configured space too, when it has custody of its own. A space
    // with none has nothing to probe, and its absence is the quarantine
    // above rather than a master-key fault.
    if (!boot || *space != system) && provider.current_epoch(space).is_ok() {
        probes.push(space.clone());
    }
    for space in probes {
        if let Err(e) =
            provider.blind_index(&space, "$custody", "probe", ordo_crypto::BlindValue::Null)
        {
            return Err(BootRefusal::Custody(ordo_crypto::KeyError::broken(
                format!(
                    "custody for space `{}` exists but this master key does not open it ({e})\n  \
                 the wrapped keys are in `$keycustody`; the master is not, and is not recoverable \
                 from them",
                    space.0
                ),
            )));
        }
    }
    Ok(Arc::new(provider))
}

/// The custody the boot selects (`ORDO_KEY_PROVIDER` and the settings each
/// provider reads), and the tightened settings it uses. The master is
/// opened once here so a wrong one is refused before the dial; nothing is
/// kept. The boot calls it, and so does a command that acts with no host
/// up ([`direct_custody`]), so both read the same settings.
pub(super) fn custody_from_env(
) -> Result<(CustodyChoice, Vec<crate::tightened::Tightened>), BootRefusal> {
    let provider = required(
        needed::KEY_PROVIDER,
        "custody is selected explicitly, never inferred from which other variables are set",
    )?;
    let dev_unsafe = ordo_crypto::master::dev_unsafe_from_env();
    let mut tightened = Vec::new();
    let custody = match provider.trim() {
        "local" => {
            // S6-009, ruled 2026-09-28: one HMAC is the whole stretch,
            // so outside development the env master is refused. Since
            // 2026-11-02 that refusal reaches a new deployment only; a
            // running one serves with a warning. Which it is needs the
            // database, so it is settled after the dial.
            if !dev_unsafe {
                tightened.push(crate::tightened::Tightened::new(
                    "ORDO_KEY_PROVIDER",
                    "local",
                    "2026-09-29",
                    ordo_crypto::master::env_master_refusal(),
                ));
            }
            // Opened here rather than at construction so the refusal
            // lands before the dial, with every other refusal. The
            // bytes are dropped; `build_custody` opens the source again
            // once the pool exists.
            ordo_crypto::master::MasterKeySource::Env
                .open()
                .map_err(BootRefusal::Custody)?;
            CustodyChoice::Local
        }
        "sealed-master" => {
            let path = std::path::PathBuf::from(required(
                needed::MASTER_KEY_FILE,
                "`sealed-master` needs the file `ordo keys seal-master` wrote",
            )?);
            let passphrase = std::path::PathBuf::from(required(
                needed::MASTER_KEY_PASSPHRASE_FILE,
                "the sealed file and its passphrase are separable on purpose; \
                 neither alone opens anything",
            )?);
            // Opened before the dial too — a wrong passphrase or a
            // missing file should cost milliseconds, not a pool
            // timeout. Argon2id at the pinned profile is ~50ms of the
            // boot, once.
            ordo_crypto::master::MasterKeySource::SealedFile {
                path: path.clone(),
                passphrase: passphrase.clone(),
            }
            .open()
            .map_err(BootRefusal::Custody)?;
            CustodyChoice::SealedMaster { path, passphrase }
        }
        "test" if dev_unsafe => CustodyChoice::Test,
        "test" => {
            return Err(BootRefusal::Invalid {
                var: "ORDO_KEY_PROVIDER",
                detail: "`test` seals under a master key published in this repository; \
                         set ORDO_DEV_UNSAFE_TEST_KEYS=1 if that is genuinely what you want"
                    .into(),
            })
        }
        other => {
            return Err(BootRefusal::Invalid {
                var: "ORDO_KEY_PROVIDER",
                detail: format!("`{other}` is not a provider (local | sealed-master | test)"),
            })
        }
    };
    Ok((custody, tightened))
}

/// The text Postgres returns for an authentication failure names neither
/// `ORDO_PG_PASSWORD` nor the fact that this client never reads
/// `PGPASSWORD`. Both are exactly what the operator needs.
pub(super) fn with_password_hint(text: &str) -> String {
    let auth = text.contains("password")
        || text.contains("authentication")
        || text.contains("28P01")
        || text.contains("28000");
    if auth {
        format!(
            "{text}\n  set ORDO_PG_PASSWORD (or ORDO_PG_PASSWORD_FILE) if this server requires \
             one. The pool does not read PGPASSWORD. A password in ORDO_PG_PASSWORD is fixed \
             until a restart; one in ORDO_PG_PASSWORD_FILE is read again when the server \
             refuses it, so a rotation needs no restart"
        )
    } else {
        text.to_string()
    }
}

/// The boot refusal for a pool that would not dial. When the server could
/// not be reached at all, the text names `ORDO_PG_HOST:ORDO_PG_PORT` with
/// their values (never the password) and what to check. A TLS refusal says
/// what to do itself. This is the one place the host turns a connect error
/// into its boot message.
pub(super) fn connect_refusal(e: &PoolError, host: &str, port: u16) -> BootRefusal {
    let text = e.to_string();
    if e.tls_refused().is_some() {
        return BootRefusal::Database(text);
    }
    let unreachable = e.is_unreachable();
    let text = with_password_hint(&text);
    if unreachable {
        BootRefusal::Database(format!(
            "{text}\n  could not reach ORDO_PG_HOST:ORDO_PG_PORT, which is {host}:{port}. \
             Check that Postgres is running and listening there, that the name resolves \
             from this process, and that no firewall or network rule blocks the port"
        ))
    } else {
        BootRefusal::Database(text)
    }
}

#[cfg(test)]
mod connect_refusal_tests {
    use super::*;

    /// A real refusal: nothing listens on a port that was just given back.
    #[tokio::test]
    async fn an_unreachable_database_names_host_and_port() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            l.local_addr().expect("address").port()
        };
        let cfg = ordo_exec::PoolConfig {
            host: "127.0.0.1".into(),
            port,
            ..ordo_exec::PoolConfig::from_env()
        };
        let Err(e) = ordo_exec::Pool::connect(cfg).await else {
            panic!("nothing listens there");
        };
        let m = connect_refusal(&e, "deployment-db", 5432).to_string();
        assert!(m.contains("ORDO_PG_HOST:ORDO_PG_PORT"), "{m}");
        assert!(m.contains("deployment-db:5432"), "{m}");
        assert!(m.contains("Check that Postgres is running"), "{m}");
    }

    #[test]
    fn other_database_errors_are_left_alone() {
        let m = connect_refusal(&PoolError::db("the relation refused"), "h", 1).to_string();
        assert!(!m.contains("ORDO_PG_HOST"), "{m}");
    }
}
