//! `ordo keys` — the key ceremony.
//!
//! Custody that only a running server can create is custody nobody
//! performed. The ceremony (`seal-master`, `init`, `rewrap-master`) and
//! the epoch lifecycle (`status`, `rotate`, `reseal`, `destroy`), all
//! `--as`-attributed the way every other deployment command already is.
//!
//! # The epoch lifecycle, in the order a deployment owner meets it
//!
//! `rotate` mints the next epoch and enqueues the re-seal pass
//! (`plan-production-ops.md` K1); the `keys.reseal` worker on the
//! deployment moves every ciphertext off the old epoch. `status` answers
//! "is it finished, and if not, where is it stuck" without reading a
//! table. `reseal` is the **forced re-encrypt after an exposure**: it
//! enqueues a pass for every retired epoch that still holds anything, and
//! it is idempotent. `destroy` is the K2 gate: it counts every
//! population, refuses by name with the number, prints the one
//! consequence nothing can undo, and takes a `--confirm` token that names
//! the space and the epoch so a copied command for another space refuses.
//!
//! # A tenant is never provisioned as a boot side effect
//!
//! `LocalKeyProvider::release` refuses an unknown space *"rather than
//! silently creating keys, so a typo cannot mint a tenant"*, and the server
//! honours that: it refuses to boot when `ORDO_SPACE` names a tenant it has
//! no custody for, and prints this command. A binary that provisioned
//! whatever `ORDO_SPACE` said would turn a typo into a brand-new tenant
//! with brand-new keys, serving an empty space that looks perfectly
//! healthy, which is exactly what `TestProvider` does as a *convenience*,
//! with its own doc warning that it is convenience for fixtures and not a
//! custody model.
//!
//! **The one space that does not come from here** is
//! `ordo_host::provision::SYSTEM_SPACE`, the platform's own home, created
//! by the boot since checklist 17v. It is told apart from a tenant by where
//! its name comes from: a constant compiled into the binary, read from no
//! variable and no command line, so nothing a deployment owner can mistype selects
//! it. This command still creates every tenant.
//!
//! # There is no escrow and there is no recovery
//!
//! Pinned by `implementation.md`: *"No silent escrow, ever. A recovery path
//! the user did not choose is a custody position they did not consent to."*
//! The consequence is one sentence and every one of these commands prints
//! it rather than letting a deployment owner infer it:
//!
//! > The property that makes crypto-erasure real — that destroying key
//! > material is a delete, not a derivation — is the same property that
//! > makes losing key material unrecoverable.
//!
//! Splitting the passphrase across custodians (two-of-three, an envelope in
//! a safe) is a **deployment owner practice this document describes and the
//! platform does not implement**. Building Shamir into `ordo-crypto` would
//! add a threshold scheme to a crate whose entire dependency list is three
//! crates, to solve a problem an envelope and a policy already solve — and
//! it would make the platform a participant in a recovery story the ruling
//! deliberately leaves to the person whose data it is.

use ordo_exec::SecurityLogTx;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ordo_crypto::master;
use ordo_crypto::KeyProvider;
use ordo_exec::keystore::{self, PgKeyStore};
use ordo_exec::reseal;
use ordo_exec::{Pool, PoolConfig};

use crate::deploy_wait;
use crate::deployment::tenant_pool;
use crate::deployment::{Flags, Outcome};

/// The loss table, printed by every command that creates or moves key
/// material. Four lines, because a deployment owner who reads it once and acts on
/// it is worth more than a paragraph nobody finishes.
const LOSS: &str = "\n\
     Back up the sealed file and the passphrase SEPARATELY, to somewhere\n\
     that is not this deployment's database. There is no escrow and no\n\
     recovery: the property that makes crypto-erasure real is the property\n\
     that makes losing key material unrecoverable.\n";

pub fn run(sub: &str, flags: Flags, cfg: PoolConfig) -> Outcome {
    match sub {
        "seal-master" => seal_master(flags),
        "init" => init(flags, cfg),
        "rewrap-master" => rewrap_master(flags, cfg),
        "status" => status(flags, cfg),
        "rotate" => rotate(flags, cfg),
        "reseal" => reseal_cmd(flags, cfg),
        "destroy" => destroy(flags, cfg),
        "clear-fence" => clear_fence(flags, cfg),
        other => Outcome::usage(format!(
            "unknown `ordo keys` command `{other}` \
             (seal-master | init | rewrap-master | status | rotate | reseal | destroy | \
             clear-fence)"
        )),
    }
}

// ── seal-master ──────────────────────────────────────────────────────────

/// `ordo keys seal-master --out <path> [--key-id <id>] --passphrase-file <p>
///  [--from-env]`
///
/// Mints 32 CSPRNG bytes, derives the KEK with argon2id at the pinned
/// profile, writes the `ordo-master-v1` file, and prints the key id and a
/// **fingerprint** — enough to tell two master keys apart in a log and
/// useless for recovering either. It never prints the key and never writes
/// it anywhere but the sealed file.
///
/// `--from-env` seals the key the deployment already runs on instead of a
/// fresh one: the bytes `MasterKeySource::Env` derives from
/// `ORDO_MASTER_KEY` (the same parsing the `local` provider uses, so
/// `ORDO_MASTER_KEY_FILE` naming a plaintext file works too). A deployment
/// that ran on the env provider moves to `sealed-master` with every SMK
/// still unwrapping, and nothing is re-wrapped (owner, task
/// `the-live-deployment-stopped-starting-after`, ask 1). An unset or short
/// variable is refused by name before anything is written. This path does
/// not need `ORDO_DEV_UNSAFE_TEST_KEYS`: it is how a deployment leaves the
/// env master, not a way to keep using it.
///
/// The passphrase comes from a **file**, not from a prompt and not from a
/// flag. A flag is in the shell history and in `ps`; a prompt cannot be
/// scripted, and a ceremony that cannot be scripted is a ceremony somebody
/// performs by hand differently each time. A file is what the orchestrator's
/// secret store already mounts.
fn seal_master(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&["--out", "--key-id", "--passphrase-file", "--from-env"]) {
        return Outcome::usage(e);
    }
    let out = match flags.require("--out") {
        Ok(v) => PathBuf::from(v),
        Err(e) => return Outcome::usage(e),
    };
    let pass_file = match flags.require("--passphrase-file") {
        Ok(v) => PathBuf::from(v),
        Err(e) => return Outcome::usage(e),
    };
    let key_id = flags
        .named
        .get("--key-id")
        .cloned()
        .unwrap_or_else(default_key_id);

    let pass = match std::fs::read_to_string(&pass_file) {
        Ok(p) => p.trim_end_matches(['\n', '\r']).to_string(),
        Err(e) => {
            return Outcome::failed(format!("passphrase file {}: {e}\n", pass_file.display()))
        }
    };
    if pass.len() < 12 {
        return Outcome::failed(
            "a master-key passphrase is at least 12 characters. There is one argon2id\n\
             derivation between it and every space's keys, and no second factor.\n"
                .into(),
        );
    }

    let (sealed, source) = if flags.has("--from-env") {
        // The env provider's own parsing, not a second one: a key that
        // reads differently here would seal a file that opens nothing the
        // deployment wrote. Its refusals already name ORDO_MASTER_KEY.
        let running = match master::MasterKeySource::Env.open() {
            Ok(m) => m,
            Err(e) => {
                return Outcome::failed(format!(
                    "--from-env: {e}\n  the key is read from this command's own environment, so run it \
                     where ORDO_MASTER_KEY is set to the running deployment's value\n"
                ))
            }
        };
        (
            master::seal_master_bytes(&out, &key_id, &running, pass.as_bytes()),
            "ORDO_MASTER_KEY (the running key; nothing to re-wrap)",
        )
    } else {
        (master::seal_master(&out, &key_id, pass.as_bytes()), "new")
    };
    match sealed {
        Ok(fingerprint) => Outcome::ok(format!(
            "sealed  {}\nkey-id  {key_id}\nfp      {fingerprint}\nsource  {source}\n{LOSS}",
            out.display()
        )),
        Err(e) => Outcome::failed(format!("{e}\n")),
    }
}

/// A key id nobody has to invent: the date. Ids exist to tell two master
/// keys apart in a log, and "which one is older" is the question actually
/// asked when there are two.
fn default_key_id() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("master-{secs}")
}

// ── init ─────────────────────────────────────────────────────────────────

/// `ordo keys init --space <s> --as <who>` (+ the master-key flags)
///
/// Creates `$keycustody` if absent, then mints the space's SMK and epoch
/// 1's DEK. Idempotent, also when two run at once: custody is minted only for
/// a space with no key, so a deployment owner who runs it twice gets the same
/// answer rather than a second tenant.
fn init(flags: Flags, cfg: PoolConfig) -> Outcome {
    if let Err(e) = flags.only(&[
        "--space",
        "--as",
        "--db",
        "--master-key-file",
        "--passphrase-file",
    ]) {
        return Outcome::usage(e);
    }
    let space = match flags.require("--space") {
        Ok(v) => ordo_crypto::SpaceId(v.to_string()),
        Err(e) => return Outcome::usage(e),
    };
    let actor = match flags.require("--as") {
        Ok(v) => v.to_string(),
        Err(e) => return Outcome::usage(e),
    };
    let master = match master_from(&flags) {
        Ok(m) => m,
        Err(e) => return Outcome::failed(e),
    };

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return Outcome::failed(format!("runtime: {e}\n")),
    };
    // Idempotent, and it stays here: this command runs against databases no
    // server has booted against yet. Since 17v the server creates the same
    // table on the way up, so whichever reaches an empty database first
    // makes it, and neither has minted custody for anybody's tenant by
    // doing so.
    let pool = match rt.block_on(Pool::connect(cfg.clone())) {
        Ok(p) => p,
        Err(e) => return Outcome::failed(format!("database: {e}\n")),
    };
    if let Err(e) = rt.block_on(keystore::ensure_tables(&pool)) {
        return Outcome::failed(format!("$keycustody: {e}\n"));
    }

    let store = match PgKeyStore::open(cfg) {
        Ok(s) => s,
        Err(e) => return Outcome::failed(format!("{e}\n")),
    };
    // `plan-production-ops.md` R1b, the same check `runtime.rs::build_custody`
    // runs on every boot: `$keycustody` holds wrapped keys, never the master,
    // and never the key `derive_from_secret` would produce from it.
    if store.holds_bytes(&master) || store.holds_bytes(&master::derive_from_secret(&master)) {
        return Outcome::failed(
            "the master key is stored inside `$keycustody` — wrapped keys belong in the \
             backup, the master does not\n  remedy: remove the offending row, then rotate the \
             master with `ordo keys rewrap-master`\n"
                .into(),
        );
    }
    let provider = ordo_crypto::LocalKeyProvider::from_master(master, Box::new(store));
    let existed = provider.current_epoch(&space).is_ok();
    if let Err(e) = provider.create_space(&space) {
        return Outcome::failed(format!("{e}\n"));
    }
    // Provisioning is a decision about a space, and a decision about a
    // space belongs in the security-event stream — the exit ops' precedent.
    // `--as` is asserted, never authenticated: this tool holds database
    // credentials, so it attributes rather than proves.
    let recorded = rt.block_on(record_provisioned(&pool, &space, &actor, existed));

    let epoch = provider.current_epoch(&space).unwrap_or(0);
    let verdict = if existed {
        "already provisioned — nothing minted"
    } else {
        "provisioned"
    };
    Outcome::ok(format!(
        "space   {}\nstatus  {verdict}\nepoch   {epoch}\nas      {actor}\naudit   {recorded}\n{}",
        space.0,
        if existed { "" } else { LOSS }
    ))
}

/// Append a `custody-action` to the space's security-event stream.
///
/// Best-effort and **said so in the output**: a ceremony that refused
/// because an audit append failed would leave a deployment owner with custody
/// half-created and no way to tell. The stream is the record of the
/// decision, not the mechanism of it.
async fn record_provisioned(
    pool: &Pool,
    space: &ordo_crypto::SpaceId,
    actor: &str,
    existed: bool,
) -> String {
    if existed {
        return "not recorded (nothing changed)".into();
    }
    record_custody(pool, space, actor, OP_KEYS_INIT, "space_provisioned").await
}

/// The op each custody record carries. Dotted, because the recorder keeps an
/// op only when it is `[A-Za-z0-9._-]` and records anything else, spaces
/// included, as `<unprintable>` (reported fix 25o).
pub const OP_KEYS_INIT: &str = "ordo.keys.init";
pub const OP_KEYS_ROTATE: &str = "ordo.keys.rotate";
pub const OP_KEYS_RESEAL: &str = "ordo.keys.reseal";
pub const OP_KEYS_DESTROY: &str = "ordo.keys.destroy";
pub const OP_KEYS_CLEAR_FENCE: &str = "ordo.keys.clear-fence";

/// Append one `custody-action` to the space's security-event stream. The
/// shape every command in this module records through.
async fn record_custody(
    pool: &Pool,
    space: &ordo_crypto::SpaceId,
    actor: &str,
    op: &str,
    action: &str,
) -> String {
    let recorder = ordo_secevent::Recorder::default();
    recorder.observe(
        ordo_secevent::Observation {
            space: Some(ordo_commandlog::SpaceId(space.0.clone())),
            subject: ordo_secevent::Subject::member(actor),
            op: op.into(),
            kind: ordo_secevent::EventKind::CustodyAction {
                action: action.into(),
            },
            at: ordo_commandlog::Timestamp(now_ms()),
            correlation: ordo_secevent::correlation::mint(),
        },
        ordo_secevent::Relationship::Member,
    );
    let entries = recorder.drain_all(ordo_commandlog::Timestamp(now_ms()));
    // One transaction for the window, the way the drain does it: the
    // entries of one act belong together.
    let tx = match pool.begin().await {
        Ok(t) => t,
        Err(e) => return format!("NOT RECORDED ({e}) — the ceremony still happened"),
    };
    if let Err(err) = tx.append_security_entries(&entries).await {
        return format!("NOT RECORDED ({err}) — the ceremony still happened");
    }
    let n = entries.len();
    match tx.commit().await {
        Ok(()) => format!("recorded ({n} entry)"),
        Err(e) => format!("NOT RECORDED ({e}) — the ceremony still happened"),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ── rewrap-master ────────────────────────────────────────────────────────

/// `ordo keys rewrap-master --from <old> --from-passphrase-file <p>
///  --to <new> --to-passphrase-file <p> --as <who>`
///
/// Reads every `$keycustody` SMK row, unwraps under the old master,
/// re-wraps under the new, **in one transaction**.
///
/// **This is not SMK rotation and the two must not be confused**, because
/// their costs differ by orders of magnitude:
///
/// | | moves | cost |
/// |---|---|---|
/// | master re-wrap (this) | the wrapping of each space's SMK | one row per space; no envelope and **no digest** moves |
/// | SMK rotation | every blind-index key, since BIKs are SMK-derived | a full re-index of every `sealed indexed` column |
/// | DEK rotation | the write epoch; old epochs stay readable | free at rotation, then a re-seal pass |
///
/// The new file must already exist — written by `seal-master` — so the
/// deployment owner has had one chance to back it up before anything depends on it.
fn rewrap_master(flags: Flags, cfg: PoolConfig) -> Outcome {
    if let Err(e) = flags.only(&[
        "--from",
        "--from-passphrase-file",
        "--to",
        "--to-passphrase-file",
        "--as",
        "--db",
        "--dry-run",
    ]) {
        return Outcome::usage(e);
    }
    let (from, from_pass, to, to_pass) = match (
        flags.require("--from"),
        flags.require("--from-passphrase-file"),
        flags.require("--to"),
        flags.require("--to-passphrase-file"),
    ) {
        (Ok(a), Ok(b), Ok(c), Ok(d)) => (
            PathBuf::from(a),
            PathBuf::from(b),
            PathBuf::from(c),
            PathBuf::from(d),
        ),
        (a, b, c, d) => {
            let e = [a.err(), b.err(), c.err(), d.err()]
                .into_iter()
                .flatten()
                .next()
                .unwrap_or_default();
            return Outcome::usage(e);
        }
    };
    let actor = match flags.require("--as") {
        Ok(v) => v.to_string(),
        Err(e) => return Outcome::usage(e),
    };

    let old = match open_file(&from, &from_pass) {
        Ok(m) => m,
        Err(e) => return Outcome::failed(e),
    };
    let new = match open_file(&to, &to_pass) {
        Ok(m) => m,
        Err(e) => return Outcome::failed(e),
    };
    if old == new {
        return Outcome::failed(
            "`--from` and `--to` hold the same master key; a re-wrap to itself is a \
             no-op that would look like it worked\n"
                .into(),
        );
    }

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return Outcome::failed(format!("runtime: {e}\n")),
    };
    let pool = match rt.block_on(Pool::connect(cfg)) {
        Ok(p) => p,
        Err(e) => return Outcome::failed(format!("database: {e}\n")),
    };
    let dry = flags.switches.iter().any(|s| s == "--dry-run");
    match rt.block_on(keystore::rewrap_master(&pool, &old, &new, dry)) {
        Ok(spaces) => {
            let verb = if dry { "would re-wrap" } else { "re-wrapped" };
            Outcome::ok(format!(
                "{verb}  {} space(s)\nfrom    {} ({})\nto      {} ({})\nas      {actor}\n\
                 note    no envelope and no blind index moved; this is a re-wrap, \
                 not an SMK rotation\n{}",
                spaces.len(),
                from.display(),
                master::key_id_of(&from).unwrap_or_default(),
                to.display(),
                master::key_id_of(&to).unwrap_or_default(),
                if dry { "" } else { LOSS }
            ))
        }
        Err(e) => Outcome::failed(format!("{e}\n")),
    }
}

// ── the epoch lifecycle: status | rotate | reseal | destroy ──────────────

/// What the four lifecycle commands share: a runtime of their own, the
/// pool, and the deployment's custody opened under the deployment owner's master.
struct Session {
    rt: tokio::runtime::Runtime,
    pool: Pool,
    provider: ordo_crypto::LocalKeyProvider,
    space: ordo_crypto::SpaceId,
    actor: String,
}

const LIFECYCLE_FLAGS: &[&str] = &[
    "--space",
    "--as",
    "--db",
    "--master-key-file",
    "--passphrase-file",
    "--reason",
    "--epoch",
    "--confirm",
    "--wait-secs",
    "--no-wait",
];

fn open_session(flags: &Flags, cfg: PoolConfig) -> Result<Session, Outcome> {
    let space = match flags.require("--space") {
        Ok(v) => ordo_crypto::SpaceId(v.to_string()),
        Err(e) => return Err(Outcome::usage(e)),
    };
    let actor = match flags.require("--as") {
        Ok(v) => v.to_string(),
        Err(e) => return Err(Outcome::usage(e)),
    };
    let master = master_from(flags).map_err(Outcome::failed)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Outcome::failed(format!("runtime: {e}\n")))?;
    // `destroy` counts on one connection while another holds the key's row.
    let counting = PoolConfig {
        size: cfg.size.max(2),
        ..cfg.clone()
    };
    let pool = rt
        .block_on(Pool::connect(counting))
        .map_err(|e| Outcome::failed(format!("database: {e}\n")))?;
    // The pass table and the payload tables: the counts read them, and a
    // deployment that has never booted has none of them yet. Both DDLs
    // are the same idempotent guards the server runs.
    rt.block_on(pool.ensure_platform_tables())
        .map_err(|e| Outcome::failed(format!("platform tables: {e}\n")))?;
    rt.block_on(ordo_exec::reseal::ensure_tables(&pool))
        .map_err(|e| Outcome::failed(format!("$reseal: {e}\n")))?;
    let store = PgKeyStore::open(cfg).map_err(|e| Outcome::failed(format!("{e}\n")))?;
    if store.holds_bytes(&master) || store.holds_bytes(&master::derive_from_secret(&master)) {
        return Err(Outcome::failed(
            "the master key is stored inside `$keycustody` — wrapped keys belong in the \
             backup, the master does not\n"
                .into(),
        ));
    }
    let provider = ordo_crypto::LocalKeyProvider::from_master(master, Box::new(store));
    if provider.current_epoch(&space).is_err() {
        return Err(Outcome::failed(format!(
            "no custody for space `{}` — run `ordo keys init --space {} --as <who>`\n",
            space.0, space.0
        )));
    }
    Ok(Session {
        rt,
        pool,
        provider,
        space,
        actor,
    })
}

/// The deployed program's schema, from the registry's active artifact.
///
/// The column counts need to know which columns are sealed, and the
/// artifact the deployment serves is the only honest source. A database
/// with no active program has no entity tables, so an empty schema is the
/// exact answer there, and the note says so rather than letting zero read
/// as "nothing to move".
fn deployed_schema(s: &Session) -> Result<(ordo_schema::Schema, Option<String>), Outcome> {
    // The registry table itself is created by `ordo apply`; a deployment
    // that never applied has no program and no entities, and an error
    // reading the table is that same absence.
    let active =
        s.rt.block_on(ordo_host::versions::Versions::on(&s.pool).active())
            .unwrap_or_default();
    let (text, note) = match active {
        Some(a) => (a.source, None),
        None => (
            String::new(),
            Some("no program is deployed; the column count covers no entity".to_string()),
        ),
    };
    let src = crate::Sources::from_parts(vec![("deployed".to_string(), text)]);
    let (schema, _) = crate::load_sources(&src)
        .map_err(|e| Outcome::failed(format!("the deployed program does not load: {e}\n")))?;
    Ok((schema, note))
}

fn now_secs() -> u64 {
    now_ms() / 1000
}

/// `YYYY-MM-DD` from Unix seconds, so the consequence prints as a date an
/// deployment owner can compare with a backup's timestamp.
fn iso_date(secs: u64) -> String {
    // Howard Hinnant's civil-from-days.
    let days = (secs / 86_400) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// What is under one epoch, as far as this command can count it.
struct Under {
    epoch: ordo_crypto::Epoch,
    /// The space's rows, and beside them those in a column their version does
    /// not declare sealed. `None`: they are in a database that was not read, and
    /// neither were the sign-in connections beside them.
    rows: Option<(reseal::Remaining, Vec<reseal::Undeclared>)>,
    /// What Ordo keeps sealed for itself, by table.
    own: Vec<reseal::OwnLeft>,
    /// The stored answers that no pass can move.
    shut: reseal::ShutAnswers,
}

impl Under {
    /// Nothing is under the epoch, and that was counted. Never true while
    /// anything could not be.
    fn nothing(&self) -> bool {
        self.own.is_empty()
            && matches!(&self.rows, Some((left, other)) if left.total() == 0 && other.is_empty())
    }

    /// Whether a pass has something to move.
    fn movable(&self) -> bool {
        self.own.iter().any(|o| o.kept > 0)
            || matches!(&self.rows, Some((left, other))
                if left.total() > left.connections + left.own || !other.is_empty())
    }

    /// The counts by population. "?" is one that cannot be made.
    fn cells(&self) -> [String; 7] {
        use reseal::Population::{Connections, Own};
        reseal::Population::ALL.map(|p| match (&self.rows, p) {
            (Some(_), Connections) | (_, Own) => self
                .own
                .iter()
                .filter(|o| o.population == p)
                .map(|o| o.kept + o.unreadable.len())
                .sum::<usize>()
                .to_string(),
            (Some((left, _)), p) => left.of(p).to_string(),
            (None, _) => "?".into(),
        })
    }

    /// The same as words: `payloads 1, columns 0`.
    fn counts(&self) -> String {
        let named = reseal::Population::ALL.into_iter().zip(self.cells());
        named
            .filter(|(_, n)| n != "?")
            .map(|(p, n)| format!("{p} {n}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// One line for each kind that is more than a number: the tables of
    /// Ordo's own, and the columns the version of the rows does not declare.
    fn kinds(&self) -> Vec<String> {
        let mut out = Vec::new();
        for o in &self.own {
            if o.kept > 0 {
                out.push(format!("{} value(s) in `{}`", o.kept, o.table));
            }
            if !o.unreadable.is_empty() {
                out.push(format!(
                    "{} that no key opens. To fix it: {}",
                    rows_of(o.table, &o.unreadable),
                    way_out(o.table)
                ));
            }
        }
        for u in self.rows.iter().flat_map(|(_, other)| other) {
            out.push(undeclared(u, self.epoch));
        }
        let reseal::ShutAnswers {
            count,
            expired,
            at_text,
        } = self.shut;
        if at_text > 0 {
            let window = &ordo_exec::replay_cache::WINDOW;
            out.push(format!(
                "{at_text} answer(s) in `$idempotency` from before this Ordo stored request keys \
                 as hashes. They are sound, and a request that is sent again is still answered \
                 from them. No pass moves them, because only the client has the key they were \
                 sealed with. They keep the epoch for at most {} after they were stored ({} as \
                 this command is set; the server goes by its own). To fix it: wait. The server's \
                 `answers.sweep` job drops each of them once it is past that",
                hours(window.checked()),
                window.name
            ));
        }
        if count > 0 {
            // For the reader only. The window is this command's own setting, and
            // the server drops an answer by its. Nothing is decided by it: an
            // epoch is kept by every answer still under it, expired or not.
            let window = &ordo_exec::replay_cache::WINDOW;
            out.push(format!(
                "{count} answer(s) in `$idempotency` that no key opens, so no pass moves them. \
                 {expired} of them past the {} in which a request that is sent again is \
                 answered from them ({} as this command is set; the server goes by its own). To \
                 fix it: wait. The server's `answers.sweep` job drops each of them once it is \
                 past that",
                hours(window.checked()),
                window.name
            ));
        }
        out
    }
}

/// `secs` in hours, where it is whole hours.
fn hours(secs: u64) -> String {
    match secs % 3_600 {
        0 => format!("{} h", secs / 3_600),
        _ => format!("{secs} s"),
    }
}

/// What was found, and no more: a sealed value begins with its epoch's number,
/// and a column of plain bytes that a version let go may begin the same way.
fn undeclared(u: &reseal::Undeclared, epoch: ordo_crypto::Epoch) -> String {
    format!(
        "{} value(s) in `{}`.`{}` begin with the number of epoch {epoch}, in a column the \
         version of these rows does not declare. A pass moves those that are sealed. What it \
         leaves is plain bytes that begin that way, or a value that no key opens: finish or \
         cancel the change that made the column, or prune it",
        u.count, u.entity, u.column
    )
}

/// The rows by name, never what is in them.
fn rows_of(table: &str, rows: &[String]) -> String {
    let named: Vec<String> = rows.iter().map(|r| format!("`{r}`")).collect();
    format!(
        "{} value(s) in `{table}` (row {})",
        rows.len(),
        named.join(", ")
    )
}

/// What the deployment owner can do about a value Ordo keeps in `table` that no
/// key opens.
fn way_out(table: &str) -> &'static str {
    match table {
        "$secrets" => {
            "set the secret of that name again with `std.deployment.setSecret`, or remove it with \
             `std.deployment.removeSecret`"
        }
        "$tenantconnection" => {
            "give the connection its client secret again with `std.space.updateConnection`"
        }
        "$secondfactor" => {
            "delete the row. That person's authenticator app then no longer counts, and they set \
             it up again"
        }
        "$securitykey" => {
            "delete the row and start the server again. It makes a new key, and whoever checks \
             the security log needs the new public key"
        }
        "$rehearsal_key" | "$clone_key" => {
            "delete the row. Ordo makes a new key at the next use, and the deployments that were \
             given the old public key need the new one"
        }
        _ => "store the value again, or delete the row",
    }
}

/// Where the space's rows are, and whether they can be counted.
struct Rows {
    /// The space's own database, when it has one and it was read.
    tenant: Option<Pool>,
    /// The schema of the version the rows are at. `Err` says why there is none,
    /// and then nothing in the rows can be counted.
    schema: Result<Arc<ordo_schema::Schema>, String>,
    note: Option<String>,
}

impl Rows {
    fn at<'a>(&'a self, s: &'a Session) -> reseal::Databases<'a> {
        reseal::Databases {
            control: &s.pool,
            tenant: self.tenant.as_ref(),
        }
    }
}

/// Reach the space's rows: in this database, or in its own. One that does not
/// answer is not a failure of the command, which says what it could not count.
fn reach(flags: &Flags, s: &Session) -> Result<Rows, Outcome> {
    let own = match s.rt.block_on(reseal::attached(&s.pool, &s.space)) {
        Ok(own) => own,
        Err(e) => return Err(Outcome::failed(format!("{e}\n"))),
    };
    let Some(own) = own else {
        return deployed_schema(s).map(|(schema, note)| Rows {
            tenant: None,
            schema: Ok(Arc::new(schema)),
            note,
        });
    };
    let space = ordo_commandlog::SpaceId(s.space.0.clone());
    let read = s.rt.block_on(async {
        let (pool, _) = tenant_pool(flags, &s.pool, &space)
            .await
            .map_err(|o| o.report)?
            .ok_or("it is not in the directory any more")?;
        let programs = reseal::Programs::default();
        let schema = programs
            .of(&s.pool, &pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok::<_, String>((pool, schema))
    });
    Ok(match read {
        Ok((pool, schema)) => Rows {
            tenant: Some(pool),
            schema: Ok(schema),
            note: None,
        },
        Err(why) => {
            let why = format!(
                "the rows of `{}` are in its own database `{}`, and what is sealed there could \
                 not be counted: {}. Keep every epoch until it can",
                s.space.0,
                own.db,
                why.trim().trim_end_matches('.')
            );
            Rows {
                tenant: None,
                schema: Err(why.clone()),
                note: Some(why),
            }
        }
    })
}

/// Count what is under `epoch`.
fn under(s: &Session, rows: &Rows, epoch: ordo_crypto::Epoch) -> Result<Under, Outcome> {
    let counted = s.rt.block_on(async {
        let counts = match &rows.schema {
            Ok(schema) => {
                reseal::countable(rows.at(s), &s.space).await?;
                Some((
                    reseal::remaining(rows.at(s), schema, &s.provider, &s.space, epoch).await?,
                    reseal::undeclared(rows.at(s), schema, &s.space, epoch).await?,
                ))
            }
            Err(_) => None,
        };
        let own = reseal::own_left(rows.at(s), &s.provider, &s.space, epoch).await?;
        let shut = match &counts {
            Some((left, _)) if left.answers > 0 => {
                let chunk = ordo_host::settings_declared::RESEAL_CHUNK.checked() as usize;
                reseal::shut_answers(rows.at(s), &s.provider, &s.space, epoch, chunk).await?
            }
            _ => reseal::ShutAnswers::default(),
        };
        Ok::<_, reseal::ResealError>(Under {
            epoch,
            rows: counts,
            own,
            shut,
        })
    });
    counted.map_err(|e| Outcome::failed(format!("counting epoch {epoch}: {e}\n")))
}

/// `ordo keys status --as <who>`, with no space: which spaces have a re-seal
/// pass that is blocked or still open. It counts no value and needs no master
/// key.
fn status_of_all(flags: &Flags, cfg: PoolConfig) -> Outcome {
    if let Err(e) = flags.require("--as") {
        return Outcome::usage(e);
    }
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return Outcome::failed(format!("runtime: {e}\n")),
    };
    let read = rt.block_on(async {
        let pool = Pool::connect(cfg).await?;
        reseal::ensure_tables(&pool).await?;
        reseal::open_spaces(&pool).await
    });
    let open = match read {
        Ok(v) => v,
        Err(e) => return Outcome::failed(format!("database: {e}\n")),
    };
    let line = |waiting: bool| {
        let of: Vec<&str> = open
            .iter()
            .filter(|o| o.waiting == waiting)
            .map(|o| o.space.0.as_str())
            .collect();
        match of.is_empty() {
            true => "0 space(s)".to_string(),
            false => format!("{} space(s): {}", of.len(), of.join(", ")),
        }
    };
    let mut out = format!("blocked  {}\nopen     {}\n", line(false), line(true));
    if !open.is_empty() {
        out.push_str(
            "note     `ordo keys status --space <s>` says what is left in one of them, and why\n",
        );
    }
    Outcome::ok(out)
}

/// `ordo keys status --space <s> --as <who>`. Without `--space`,
/// [`status_of_all`].
///
/// Current epoch; every live epoch with its counts and what stands between it
/// and destruction; every pass row with its cursor, counts, attempts and the
/// seconds since it last advanced. A count that cannot be made is a `?`, and
/// its epoch is never called destroyable.
fn status(flags: Flags, cfg: PoolConfig) -> Outcome {
    if let Err(e) = flags.only(LIFECYCLE_FLAGS) {
        return Outcome::usage(e);
    }
    if !flags.named.contains_key("--space") {
        return status_of_all(&flags, cfg);
    }
    let s = match open_session(&flags, cfg) {
        Ok(s) => s,
        Err(o) => return o,
    };
    let rows = match reach(&flags, &s) {
        Ok(v) => v,
        Err(o) => return o,
    };
    let current = s.provider.current_epoch(&s.space).unwrap_or(0);
    let epochs = match s.rt.block_on(keystore::epochs(&s.pool, &s.space)) {
        Ok(v) => v,
        Err(e) => return Outcome::failed(format!("{e}\n")),
    };
    let read = s.rt.block_on(async {
        let passes = reseal::passes(rows.at(&s), &s.space).await?;
        Ok::<_, reseal::ResealError>((passes, reseal::unfinished(rows.at(&s), &s.space).await?))
    });
    let (passes, open) = match read {
        Ok(v) => v,
        Err(e) => return Outcome::failed(format!("{e}\n")),
    };
    let now = now_secs();

    let mut out = format!(
        "space    {}\ncurrent  epoch {current}\nepochs   {}\n",
        s.space.0,
        epochs
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    if let Some(n) = &rows.note {
        out.push_str(&format!("note     {n}\n"));
    }
    match s.rt.block_on(fence_line(&s, &rows, &epochs)) {
        Ok(line) => out.push_str(&line),
        Err(e) => return Outcome::failed(format!("the fence of `{}`: {e}\n", s.space.0)),
    }
    out.push_str(
        "\nEPOCHS\n  epoch  payloads  columns  blobrefs  objects  answers  connections  own    standing\n",
    );
    let mut kinds = String::new();
    for e in &epochs {
        let left = match under(&s, &rows, *e) {
            Ok(v) => v,
            Err(o) => return o,
        };
        let pass = open.iter().find(|r| r.from_epoch == *e).map(|r| {
            let stuck = now.saturating_sub(r.advanced_at);
            format!(
                "pass {} on {}: advanced {stuck}s ago, attempts {}",
                r.state.as_str(),
                r.population,
                r.attempts
            )
        });
        let standing = if *e == current {
            "current: new writes seal under it".to_string()
        } else if left.nothing() {
            let at = passes
                .iter()
                .filter(|r| r.from_epoch == *e)
                .filter_map(|r| r.finished_at)
                .max();
            match at {
                Some(t) => format!(
                    "destroyable: re-sealed {} (`ordo keys destroy --epoch {e}`)",
                    iso_date(t)
                ),
                None => format!("destroyable: nothing under it (`ordo keys destroy --epoch {e}`)"),
            }
        } else {
            let pass = pass.or_else(|| {
                left.movable()
                    .then(|| "retired, no pass: run `ordo keys reseal`".to_string())
            });
            match (&left.rows, pass) {
                (None, Some(pass)) => {
                    format!("cannot count the tenant's rows: keep it; {pass}")
                }
                (None, None) => "cannot count the tenant's rows: keep it".to_string(),
                (Some(_), Some(pass)) => pass,
                (Some(_), None) => "retired, and no pass moves what is left: see below".to_string(),
            }
        };
        let [payloads, columns, blobrefs, objects, answers, connections, own] = left.cells();
        out.push_str(&format!(
            "  {e:<5}  {payloads:<8}  {columns:<7}  {blobrefs:<8}  {objects:<7}  \
             {answers:<7}  {connections:<11}  {own:<5}  {standing}\n"
        ));
        for kind in left.kinds() {
            kinds.push_str(&format!("  {e:<5}  {kind}\n"));
        }
    }
    if !kinds.is_empty() {
        out.push_str(&format!("\nBY KIND\n  epoch  values\n{kinds}"));
    }
    if !passes.is_empty() {
        out.push_str(
            "\nPASSES\n  from  to  population   state    done  skipped  attempts  cursor\n",
        );
        for r in &passes {
            out.push_str(&format!(
                "  {:<4}  {:<2}  {:<11}  {:<7}  {:<4}  {:<7}  {:<8}  {}\n",
                r.from_epoch,
                r.to_epoch,
                r.population,
                r.state.as_str(),
                r.rows_done,
                r.rows_skipped,
                r.attempts,
                r.cursor
                    .as_deref()
                    .map(|c| c.replace('\u{1f}', "/"))
                    .unwrap_or_else(|| "-".into())
            ));
        }
    }
    Outcome::ok(out)
}

/// `ordo keys rotate --space <s> --reason <r> --as <who>`
///
/// The one production caller of `KeyProvider::rotate`: mints the next
/// epoch, enqueues the pass, records the decision.
fn rotate(flags: Flags, cfg: PoolConfig) -> Outcome {
    if let Err(e) = flags.only(LIFECYCLE_FLAGS) {
        return Outcome::usage(e);
    }
    let reason = match flags.require("--reason") {
        Ok(v) => v.to_string(),
        Err(e) => return Outcome::usage(e),
    };
    let s = match open_session(&flags, cfg) {
        Ok(s) => s,
        Err(o) => return o,
    };
    let rows = match reach(&flags, &s) {
        Ok(v) => v,
        Err(o) => return o,
    };
    let new = match s.rt.block_on(reseal::enqueue_rotation(
        &s.pool,
        &s.provider,
        &s.space,
        &reason,
        now_secs(),
    )) {
        Ok(e) => e,
        Err(e) => return Outcome::failed(format!("{e}\n")),
    };
    let old = new - 1;
    let left = match under(&s, &rows, old) {
        Ok(v) => v,
        Err(o) => return o,
    };
    let kinds: String = left
        .kinds()
        .iter()
        .map(|k| format!("         {k}\n"))
        .collect();
    let note = rows.note.map(|n| format!("note     {n}\n"));
    let pass = format!(
        "pass     enqueued: {}\n{kinds}{}\
         note     the deployment's keys.reseal worker moves them; \
         `ordo keys status --space {}` reports progress\n",
        left.counts(),
        note.unwrap_or_default(),
        s.space.0,
    );
    let recorded = s.rt.block_on(record_custody(
        &s.pool,
        &s.space,
        &s.actor,
        OP_KEYS_ROTATE,
        &format!("epoch_rotated {old}->{new} reason={reason}"),
    ));
    Outcome::ok(format!(
        "space    {}\nrotated  {old} -> {new}\nreason   {reason}\n{pass}as       {}\n\
         audit    {recorded}\n",
        s.space.0, s.actor,
    ))
}

/// `ordo keys reseal --space <s> --as <who>` — the forced re-encrypt.
///
/// Every retired epoch that still holds anything, or that could not be counted,
/// and has no open pass gets one, targeted at the current epoch. Idempotent: run it twice and
/// the second run enqueues nothing.
fn reseal_cmd(flags: Flags, cfg: PoolConfig) -> Outcome {
    if let Err(e) = flags.only(LIFECYCLE_FLAGS) {
        return Outcome::usage(e);
    }
    let s = match open_session(&flags, cfg) {
        Ok(s) => s,
        Err(o) => return o,
    };
    let rows = match reach(&flags, &s) {
        Ok(v) => v,
        Err(o) => return o,
    };
    let current = s.provider.current_epoch(&s.space).unwrap_or(0);
    let epochs = match s.rt.block_on(keystore::epochs(&s.pool, &s.space)) {
        Ok(v) => v,
        Err(e) => return Outcome::failed(format!("{e}\n")),
    };
    // A blocked pass is not open: this is what gives it another sweep.
    let open = match s.rt.block_on(reseal::unfinished(rows.at(&s), &s.space)) {
        Ok(mut v) => {
            v.retain(|r| r.state != reseal::PassState::Blocked);
            v
        }
        Err(e) => return Outcome::failed(format!("{e}\n")),
    };
    let mut lines = Vec::new();
    let mut others = String::new();
    for e in epochs.into_iter().filter(|e| *e != current) {
        let left = match under(&s, &rows, e) {
            Ok(v) => v,
            Err(o) => return o,
        };
        for u in left.rows.iter().flat_map(|(_, other)| other) {
            others.push_str(&format!("note     epoch {e}: {}\n", undeclared(u, e)));
        }
        // What could not be counted may be there, so it gets a pass.
        if left.nothing() {
            continue;
        }
        if open.iter().any(|r| r.from_epoch == e) {
            lines.push(format!(
                "epoch {e}: a pass is already open ({})",
                left.counts()
            ));
            continue;
        }
        match s.rt.block_on(reseal::enqueue_pass(
            &s.pool,
            &s.space,
            e,
            current,
            "forced re-encrypt",
            now_secs(),
        )) {
            Ok(_) => lines.push(format!("epoch {e}: pass enqueued ({})", left.counts())),
            Err(err) => return Outcome::failed(format!("{err}\n")),
        }
    }
    let note = rows.note.map(|n| format!("note     {n}\n"));
    let note = note.unwrap_or_default() + &others;
    if lines.is_empty() {
        return Outcome::ok(format!(
            "space    {}\nreseal   nothing to re-seal: every retired epoch is at zero\n{note}",
            s.space.0,
        ));
    }
    let recorded = s.rt.block_on(record_custody(
        &s.pool,
        &s.space,
        &s.actor,
        OP_KEYS_RESEAL,
        "reseal_forced",
    ));
    Outcome::ok(format!(
        "space    {}\n{}\n{}as       {}\naudit    {recorded}\n",
        s.space.0,
        lines
            .iter()
            .map(|l| format!("reseal   {l}"))
            .collect::<Vec<_>>()
            .join("\n"),
        note,
        s.actor,
    ))
}

/// `ordo keys destroy --space <s> --epoch <n> --as <who> --confirm <s>:<n>`
///
/// The K2 gate. Refuses the current epoch by name; refuses a non-zero
/// population by name with the count; prints the consequence and asks
/// for the token; destroys; records.
///
/// A tenant whose rows are in a database of its own is refused until that
/// database was read and everything in it counted. No flag goes past it. One
/// that ends without destroying lowers the fence it raised there, unless another
/// destroy still waits under it.
///
/// Before the key goes it waits until nothing can still be written under it
/// ([`nothing_seals_under`]), so that a script may run this right after the
/// re-seal.
fn destroy(flags: Flags, cfg: PoolConfig) -> Outcome {
    if let Err(e) = flags.only(LIFECYCLE_FLAGS) {
        return Outcome::usage(e);
    }
    let epoch: ordo_crypto::Epoch = match flags.require("--epoch").map(str::parse) {
        Ok(Ok(n)) => n,
        Ok(Err(_)) => return Outcome::usage("`--epoch` must be a number from 1 to 255".into()),
        Err(e) => return Outcome::usage(e),
    };
    // `--no-wait` looks once, and refuses if it would have to wait.
    let limit = match deploy_wait::from_flags(&flags) {
        Ok(limit) => limit.unwrap_or_default(),
        Err(e) => return Outcome::usage(e),
    };
    let s = match open_session(&flags, cfg) {
        Ok(s) => s,
        Err(o) => return o,
    };
    let rows = match reach(&flags, &s) {
        Ok(v) => v,
        Err(o) => return o,
    };
    let schema = match &rows.schema {
        Ok(schema) => schema.clone(),
        Err(why) => {
            return Outcome::failed(format!(
                "refused: epoch {epoch} was not destroyed. {why}\n  \
                 make that database answer and run this again\n"
            ))
        }
    };
    let refusal = |gate: &reseal::Gate| gate_refusal(gate, &s, epoch, rows.note.as_deref());
    let gate = match s.rt.block_on(reseal::destroy_gate(
        rows.at(&s),
        &schema,
        &s.provider,
        &s.space,
        epoch,
    )) {
        Ok(g) => g,
        Err(e) => return Outcome::failed(format!("{e}\n")),
    };
    let resealed_at = match gate {
        reseal::Gate::Clear { resealed_at } => resealed_at,
        held => return Outcome::failed(refusal(&held)),
    };
    let date = resealed_at.map(iso_date);
    let consequence = format!(
        "epoch     {epoch} in space {}\nunder it  payloads 0, columns 0, blobrefs 0, objects 0, answers 0, \
         connections 0, own 0\n\
         re-sealed {}\n\
         consequence: backups and archived log bundles taken before {} hold this epoch's \
         ciphertext and will not open for sealed fields in this space once it is destroyed. \
         Destroy only after a backup taken since the re-seal completed.\n",
        s.space.0,
        date.as_deref()
            .unwrap_or("never (nothing was ever under it)"),
        date.as_deref().unwrap_or("today"),
    );
    let token = format!("{}:{epoch}", s.space.0);
    match flags.named.get("--confirm").map(String::as_str) {
        None => {
            return Outcome::failed(format!(
                "{consequence}to proceed: add `--confirm {token}`\n"
            ))
        }
        Some(t) if t != token => {
            return Outcome::failed(format!(
                "{consequence}refused: `--confirm {t}` does not name this space and epoch \
                 (expected `--confirm {token}`)\n"
            ))
        }
        Some(_) => {}
    }
    let mut raised = None;
    let done = s.rt.block_on(async {
        let tenant = rows.tenant.as_ref();
        let waited = nothing_seals_under(&s, tenant, epoch, limit, &mut raised).await?;
        // Counted again, now that the count cannot grow.
        let at = rows.at(&s);
        match reseal::destroy(at, &schema, &s.provider, &s.space, epoch, raised).await {
            Ok(reseal::Gate::Clear { .. }) => Ok(waited),
            Ok(held) => Err(refusal(&held)),
            Err(e) => Err(format!("{e}\n")),
        }
    });
    let let_go = match (raised, &rows.tenant) {
        (Some(raised), Some(tenant)) => {
            s.rt.block_on(keystore::release_fence(&s.pool, tenant, &s.space, raised))
                .map(|_| ())
        }
        _ => Ok(()),
    };
    let waited = match (done, let_go) {
        // What stays of the fence is right: the key is gone.
        (Ok(waited), _) => waited,
        (Err(why), Ok(())) => {
            // Another destroy holds the fence, or one was killed.
            let note = s.rt.block_on(async {
                let epochs = keystore::epochs(&s.pool, &s.space).await.ok()?;
                fence_note(&s, &rows, &epochs).await.ok()?
            });
            let note = note.unwrap_or_default();
            return Outcome::failed(format!("{why}{note}"));
        }
        (Err(why), Err(e)) => {
            return Outcome::failed(format!(
                "{why}  the fence in the tenant's database was not lowered: {e}\n  until it is, \
                 that database refuses some sealed values. Run `{}`\n",
                clear_fence_command(&s)
            ))
        }
    };
    let recorded = s.rt.block_on(record_custody(
        &s.pool,
        &s.space,
        &s.actor,
        OP_KEYS_DESTROY,
        &format!("epoch_destroyed {epoch}"),
    ));
    Outcome::ok(format!(
        "{consequence}{waited}destroyed epoch {epoch}\nas        {}\naudit     {recorded}\n",
        s.actor
    ))
}

fn clear_fence_command(s: &Session) -> String {
    let space = &s.space.0;
    format!(
        "ordo keys clear-fence --space {space} --as {} --confirm {space}",
        s.actor
    )
}

/// The line of `status` on the fence in the tenant's own database, when there
/// is one. A fence over an epoch whose key is there was left behind.
async fn fence_line(
    s: &Session,
    rows: &Rows,
    epochs: &[ordo_crypto::Epoch],
) -> Result<String, ordo_exec::PoolError> {
    let Some(tenant) = &rows.tenant else {
        return Ok(String::new());
    };
    let Some(fence) = keystore::fence_of(tenant, &s.space).await? else {
        return Ok(String::new());
    };
    let mut line = format!(
        "fence    the tenant's database refuses epochs below {}\n",
        fence.lowest
    );
    let holds = keystore::holds_on_fence(tenant, &s.space).await?;
    if holds > 0 {
        line.push_str(&format!(
            "held     by {holds} `ordo keys destroy`, which lets go of it when it ends. If none is \
             running, one was killed: `{}`\n",
            clear_fence_command(s)
        ));
    }
    let note = fence_note(s, rows, epochs).await?.unwrap_or_default();
    Ok(line + &note)
}

/// The note on a fence that refuses an epoch whose key is there.
async fn fence_note(
    s: &Session,
    rows: &Rows,
    epochs: &[ordo_crypto::Epoch],
) -> Result<Option<String>, ordo_exec::PoolError> {
    let Some(tenant) = &rows.tenant else {
        return Ok(None);
    };
    let fence = keystore::fence_of(tenant, &s.space).await?;
    let over = keystore::lowest_whole(epochs)
        .filter(|lowest| fence.is_some_and(|fence| fence.refuses(*lowest)));
    Ok(over.map(|epoch| {
        format!(
            "note     epoch {epoch} is refused there and its key was not destroyed. Uploads, \
             backfills and sign-in connections sealed under it are turned away. An `ordo keys \
             destroy` is running, or one was stopped, or the control database was restored to \
             before one. If none is running: `{}`\n",
            clear_fence_command(s)
        )
    }))
}

/// `ordo keys clear-fence --space <s> --as <who> --confirm <s>`
///
/// Lower a fence that a destruction left behind ([`keystore::clear_fence`]).
/// It takes what `destroy` takes: the master key, a name for the record and the
/// confirmation. It never lets through an epoch whose key is gone, and a
/// destruction that is running finds its fence cleared and destroys nothing.
fn clear_fence(flags: Flags, cfg: PoolConfig) -> Outcome {
    if let Err(e) = flags.only(LIFECYCLE_FLAGS) {
        return Outcome::usage(e);
    }
    let s = match open_session(&flags, cfg) {
        Ok(s) => s,
        Err(o) => return o,
    };
    let of = ordo_commandlog::SpaceId(s.space.0.clone());
    let space = &s.space.0;
    // Its version is not needed: nothing is counted.
    let tenant = match s.rt.block_on(tenant_pool(&flags, &s.pool, &of)) {
        Ok(Some((pool, _))) => pool,
        Ok(None) => {
            return Outcome::ok(format!(
                "space    {space}\nfence    none: its rows are in the control database\n"
            ))
        }
        Err(o) => return o,
    };
    if flags.named.get("--confirm") != Some(space) {
        return Outcome::failed(format!(
            "The fence in the database of `{space}` is lowered to the oldest epoch that still has \
             its key, and values sealed under it are stored there again. An `ordo keys destroy` \
             that is running for this space ends without destroying anything.\n\
             After a restore of the control database to before a rotation: values sealed since \
             that rotation have no key there and do not open. This does not bring them back.\n\
             to proceed: add `--confirm {space}`\n"
        ));
    }
    let cleared =
        s.rt.block_on(keystore::clear_fence(&s.pool, &tenant, &s.space));
    let (before, after) = match cleared {
        Ok(Some(both)) => both,
        Ok(None) => {
            return Outcome::ok(format!(
                "space    {space}\nfence    not above any key there is, and nothing holds it: \
                 nothing to clear\n"
            ))
        }
        Err(e) => return Outcome::failed(format!("the fence was not cleared: {e}\n")),
    };
    let recorded = s.rt.block_on(record_custody(
        &s.pool,
        &s.space,
        &s.actor,
        OP_KEYS_CLEAR_FENCE,
        &format!("fence_cleared {}->{}", before.lowest, after.lowest),
    ));
    Outcome::ok(format!(
        "space    {space}\nfence    {}. Nothing holds it\nas       {}\naudit    {recorded}\n",
        match after.lowest == before.lowest {
            true => format!("refuses epochs below {}, as before", after.lowest),
            false => format!(
                "refuses epochs below {}, and not below {} as before",
                after.lowest, before.lowest
            ),
        },
        s.actor
    ))
}

/// Why the gate is not clear, as the command says it.
fn gate_refusal(
    gate: &reseal::Gate,
    s: &Session,
    epoch: ordo_crypto::Epoch,
    note: Option<&str>,
) -> String {
    let space = &s.space.0;
    match gate {
        reseal::Gate::Current => format!(
            "refused: epoch {epoch} is the one new writes seal under in `{space}`; \
             `ordo keys rotate` first\n"
        ),
        reseal::Gate::Refused { population, count } => format!(
            "refused: {count} {population} still under epoch {epoch} in `{space}`\n  \
             run `ordo keys reseal --space {space} --as {}` and watch `ordo keys status`\n{}{}",
            s.actor,
            match population {
                reseal::Population::Answers => {
                    let window = &ordo_exec::replay_cache::WINDOW;
                    format!(
                        "  these are the answers in `$idempotency`, kept for a request that is \
                         sent again. A pass that ends blocked left some it cannot move: sound \
                         ones from before this Ordo stored request keys as hashes, or one that no \
                         key opens. `ordo keys status` says how many of each. None stays for more \
                         than `{}` ({} as this command is set) after it was stored: the server's \
                         `answers.sweep` job then drops it. Wait for that\n",
                        window.name,
                        hours(window.checked())
                    )
                }
                _ => String::new(),
            },
            note.map(|n| format!("note     {n}\n")).unwrap_or_default(),
        ),
        reseal::Gate::Undeclared(found) => {
            format!(
                "refused: {}. Epoch {epoch} stays until then\n  \
                 run `ordo keys reseal --space {space} --as {}` for a pass\n",
                undeclared(found, epoch),
                s.actor,
            )
        }
        reseal::Gate::Kept { table, count } => format!(
            "refused: {count} value(s) that Ordo keeps in `{table}` are still under epoch \
             {epoch} of `{space}`\n  \
             run `ordo keys reseal --space {space} --as {}` and watch `ordo keys status`\n",
            s.actor,
        ),
        reseal::Gate::Unreadable { table, rows } => format!(
            "refused: {} that say epoch {epoch} and that no key of any space opens. They may be \
             under this one\n  to fix it: {}\n",
            rows_of(table, rows),
            way_out(table)
        ),
        reseal::Gate::Clear { .. } => String::new(),
    }
}

/// Wait until nothing can still be written under `epoch`: every server has
/// read the keys since the rotation, and every transaction that was open when
/// the last one had is over ([`reseal::destroy`] says why in that order). In
/// `tenant`, the space's own database, the fence is raised between the 2, and
/// `raised` says so. The answer is the line to print; `Err` is the refusal.
async fn nothing_seals_under(
    s: &Session,
    tenant: Option<&Pool>,
    epoch: ordo_crypto::Epoch,
    limit: Duration,
    raised: &mut Option<keystore::Fence>,
) -> Result<String, String> {
    let started = Instant::now();
    let refused = |held: Vec<String>, why: &str, fix: &str| {
        format!(
            "refused: nothing was destroyed. Waited {} s, and {why}:\n{}  {fix}\n",
            started.elapsed().as_secs(),
            held.iter().map(|h| format!("  {h}\n")).collect::<String>()
        )
    };
    // Once, before the first look: a node of an older Ordo is then named.
    ordo_exec::nodes::ensure_table(&s.pool)
        .await
        .map_err(|e| format!("$nodes: {e}\n"))?;
    let since = keystore::ask_to_read_again(&s.pool, &s.space)
        .await
        .map_err(|e| format!("{e}\n"))?;
    let look = || async {
        ordo_exec::nodes::keys_behind(&s.pool, since, tenant.is_some())
            .await
            .map_err(|e| format!("the servers could not be read: {e}"))
    };
    if let Err(last) = deploy_wait::until(limit, look, Vec::is_empty).await {
        let nodes = last.as_deref().unwrap_or_default();
        let mut fix: Vec<String> = Vec::new();
        if last.is_err() || nodes.iter().any(|n| n.ends_in.is_none()) {
            fix.push(
                "restart or stop the servers that answer, or wait longer with `--wait-secs \
                 <n>`, and run this again"
                    .into(),
            );
        }
        if let Some(most) = nodes.iter().filter_map(|n| n.ends_in).max() {
            fix.push(format!(
                "nothing has to be done about a server that was killed: run this again with \
                 `--wait-secs {most}`, or in {most} s"
            ));
        }
        let held = match &last {
            Ok(nodes) => nodes
                .iter()
                .map(|n| format!("{}: {}", n.node, n.why))
                .collect(),
            Err(e) => vec![e.clone()],
        };
        return Err(refused(
            held,
            &format!("these servers may still seal under epoch {epoch}"),
            &fix.join("\n  "),
        ));
    }
    if let Some(tenant) = tenant {
        let fence = keystore::raise_fence(tenant, &s.space, epoch).await;
        *raised = Some(fence.map_err(|e| {
            format!("refused: nothing was destroyed. The tenant's database: {e}\n")
        })?);
    }
    let open = || async {
        let mut all = std::collections::BTreeSet::new();
        for pool in std::iter::once(&s.pool).chain(tenant) {
            let of = reseal::open_transactions(pool)
                .await
                .map_err(|e| format!("the open transactions could not be read: {e}"))?;
            let db = pool.config().db;
            all.extend(of.into_iter().map(|t| format!("{t} in `{db}`")));
        }
        Ok::<_, String>(all)
    };
    let before = open().await.map_err(|e| format!("{e}\n"))?;
    let look = || async {
        let now = open().await?;
        Ok(before.intersection(&now).cloned().collect::<Vec<_>>())
    };
    let left = limit.saturating_sub(started.elapsed());
    if let Err(last) = deploy_wait::until(left, look, Vec::is_empty).await {
        return Err(refused(
            last.unwrap_or_else(|e| vec![e]),
            &format!("these transactions were open and may have sealed under epoch {epoch}"),
            "let them finish, or wait longer with `--wait-secs <n>`, and run this again",
        ));
    }
    Ok(format!(
        "waited    {:.1} s: every server has read the keys since the rotation\n",
        started.elapsed().as_secs_f64()
    ))
}

fn open_file(path: &Path, pass: &Path) -> Result<[u8; 32], String> {
    let p = std::fs::read_to_string(pass)
        .map_err(|e| format!("passphrase file {}: {e}\n", pass.display()))?;
    master::open_sealed_master(path, p.trim_end_matches(['\n', '\r']).as_bytes())
        .map_err(|e| format!("{}: {e}\n", path.display()))
}

/// The master key, from the sealed file when given and from
/// `ORDO_MASTER_KEY` otherwise.
///
/// The same two sources the server has, in the same order of preference, so
/// the ceremony and the deployment cannot end up holding different keys
/// because they read the environment differently.
pub(crate) fn master_from(flags: &Flags) -> Result<[u8; 32], String> {
    match (
        flags.named.get("--master-key-file"),
        flags.named.get("--passphrase-file"),
    ) {
        (Some(f), Some(p)) => open_file(&PathBuf::from(f), &PathBuf::from(p)),
        (Some(_), None) | (None, Some(_)) => Err(
            "--master-key-file and --passphrase-file come together; neither alone opens \
             anything\n"
                .into(),
        ),
        // The same rule as the server's `local` provider (S6-009): these
        // commands mint and open the wrapped keys that reach backups, so an
        // env master is development only here too.
        (None, None) if !master::dev_unsafe_from_env() => {
            Err(format!("{}\n", master::env_master_refusal()))
        }
        (None, None) => master::MasterKeySource::Env
            .open()
            .map_err(|e| format!("{e}\n")),
    }
}
