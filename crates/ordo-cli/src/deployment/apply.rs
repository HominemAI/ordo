//! `ordo apply`.

use super::connect::{connect, pool_config};
use super::door::door_unless_direct;
use super::flags::Flags;
use super::outcome::Outcome;
use super::version_changes::UNATTRIBUTED_OWNER;
use super::version_lines::{numbered, provenance_lines};
use ordo_exec::Pool;

// ── apply / rollback / deploys ───────────────────────────────────────────

/// `ordo apply` — compile a program, store its artifact, point the
/// deployment at it, and nudge every replica.
///
/// # Why the compile gate is here and not in the registry
///
/// `ordo plan`'s document **records** an op that does not compile
/// (`error: {code, message}`) rather than failing, so `ordo check` can show
/// an author all fifty-seven ops instead of the first broken one. This is
/// the reader that turns that record back into a refusal: a registry row is
/// a promise that a node can load it, and an artifact carrying an op that
/// does not compile is a promise nobody can keep. The refusal names every
/// broken op, for the same reason `ordo check` does.
///
/// # The recorded error is not by itself the gate, and cannot be
///
/// Taking a non-null `error` as the refusal — which is what the roadmap's
/// sentence says, and what this command did in its first draft — refuses
/// every program with a caller-scoped read. `ordo plan` describes an op
/// through [`ordo_sema::bind_op_generic`], which binds with **no caller**,
/// and `$caller` in a *value* position (`tasks(assignee == $caller)`, the
/// shipped fixture's `myAssignedTasks`) is looked up in the parameter
/// environment rather than filled from the guard slot. So it records
/// `unbound_required_param`, and the op works perfectly: the load gate
/// binds the same op with a probe caller and verifies its shape, and the
/// request path binds it with the real one.
///
/// The disagreement is a defect in the describer, not in the program, and
/// the honest fix is upstream — `$caller` should be a **bind slot in the
/// artifact the way the space already is** (`ordo_plan::Space::Slot`, `$1`),
/// at which point such an op has publishable SQL and no recorded error.
/// That is an artifact-format change: it adds a slot to `bind_order` and
/// moves every op's version hash, which kills every outstanding capability
/// grant, so it is its own change with its own consent story.
///
/// Until then this command asks the second question rather than pretending
/// the first is sufficient: **does the op bind when a caller is supplied?**
/// If it does, the record is a describer limitation and is reported, not
/// refused. If it does not — the fixture's `giftOrders` filters on a sealed
/// field with no blind index — it is an author error and the apply stops.
/// Refusing on the weaker signal would be a gate that fires on correct
/// programs, which is worse than the gap it closes.
///
/// # What apply does to the schema, and what it does not
///
/// Three states, read by [`ordo_host::schema_apply::schema_state`] before
/// the artifact is stored:
///
/// - **Empty** — none of the program's tables exist and nothing is
///   serving. The schema is created whole through
///   [`ordo_host::schema_apply::create_schema`], the one DDL path the
///   platform already had for a fresh database. Before 2026-09-20 this
///   command computed the DDL only to hash it into the version, stored it
///   as text, and a first deployment meant pasting it into psql.
/// - **Matches** — the live schema holds everything this program asserts.
///   Store and activate, as always.
/// - **Behind** — the live schema lacks something the artifact asserts, so
///   the load gate would refuse it. The artifact is stored (the staged case
///   `--no-activate` exists for) and activation is **refused**, naming
///   `ordo evolve --run` as the command that moves the schema. Refusing
///   here rather than at the node is the difference between a deployment owner
///   reading the reason and a fleet logging it.
///
/// It does not run a migration. That is `ordo evolve --run`'s job, and
/// `migration.md` owns the sequence: three deploys, not a side effect of
/// one. Drops are the other way round (artifact first, then the DDL) and
/// the gate tolerates them, so a program that only drops is a match.
/// `ordo apply`, and with `--bump` once more after raising the source's
/// `@` version, when the first is refused because that version is already
/// applied with different content (owner, 2026-11-03, asks 12 and 13). The
/// file is changed only on that refusal, and only with `--bump`.
pub(super) async fn apply(flags: Flags) -> Outcome {
    let first = name_first_apply(&flags, apply_once(&flags).await);
    if first.code == 0 && flags.has("--remove-landed-prev") {
        return remove_landed_prev(&flags, first);
    }
    if first.code == 0 || !flags.has("--bump") {
        return first;
    }
    let Some((version, next)) = ordo_host::schema_apply::NameRefusal::read_taken(&first.report)
    else {
        return first;
    };
    let Some(path) = flags.positional.first() else {
        return first;
    };
    match bump_source(std::path::Path::new(path), &version, &next) {
        Ok(file) => {
            let again = apply_once(&flags).await;
            Outcome {
                report: format!(
                    "bumped     {file}: @ {version} -> @ {next}\n{}",
                    again.report
                ),
                code: again.code,
            }
        }
        Err(e) => Outcome::failed(format!("{}REFUSED  --bump: {e}\n", first.report)),
    }
}

/// Before the first program, a deployment without the identity service lets
/// in only the owners `ORDO_DEPLOYMENT_OWNERS` names
/// (`ordo_host::first_program`). The door does not say so to whoever it
/// refuses, so both ways in are said here, where only the person applying
/// reads them.
fn name_first_apply(flags: &Flags, mut done: Outcome) -> Outcome {
    if flags.direct
        || flags.named_value("--branch").is_some()
        || !done.report.contains("[access_denied]")
    {
        return done;
    }
    let path = flags.positional.first().map_or("<dir>", String::as_str);
    done.report.push_str(&format!(
        "         first program, and no identity service? Set ORDO_DEPLOYMENT_OWNERS to your \
         account id (usr_...) at the deployment, restart it, sign in and apply again.\n         \
         Or run it once where the deployment's database settings are: \
         `ordo apply {path} --as <you> --direct`\n         (docs/first-deployment.md, step 7)\n"
    ));
    done
}

/// `--remove-landed-prev`: after a clean apply, cut the `prev` marks it
/// named as landed out of the source (ruled 2026-10-04).
fn remove_landed_prev(flags: &Flags, done: Outcome) -> Outcome {
    let marks = crate::prev::read_landed(&done.report);
    if marks.is_empty() {
        return Outcome::ok(format!(
            "{}prev       no `prev` mark has landed everywhere yet\n",
            done.report
        ));
    }
    let Some(path) = flags.positional.first() else {
        return done;
    };
    match crate::prev::remove(std::path::Path::new(path), &marks) {
        Ok(cut) => {
            let mut out = done.report;
            for at in cut {
                out.push_str(&format!("removed    a landed `prev` mark at {at}\n"));
            }
            out.push_str("           apply again to store the source without it\n");
            Outcome::ok(out)
        }
        Err(e) => Outcome::failed(format!(
            "{}REFUSED  --remove-landed-prev: {e}\n",
            done.report
        )),
    }
}

/// Raise `domain … @ from` to `to` in whichever file under `path` holds the
/// header, and name that file.
fn bump_source(path: &std::path::Path, from: &str, to: &str) -> Result<String, String> {
    for file in crate::sources::files(path)? {
        let text =
            std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        if let Some(raised) = ordo_plan::artifact::with_declared(&text, from, to) {
            std::fs::write(&file, raised).map_err(|e| format!("{}: {e}", file.display()))?;
            return Ok(file.display().to_string());
        }
    }
    Err(format!(
        "no file under {} declares `@ {from}`",
        path.display()
    ))
}

async fn apply_once(flags: &Flags) -> Outcome {
    if let Err(e) = flags.only(&[
        "--bump",
        "--remove-landed-prev",
        "--label",
        "--db",
        "--as",
        "--no-activate",
        "--no-wait",
        "--wait-secs",
        "--env",
        "--branch",
        "--seed",
        "--host",
        "--token",
        "--space",
    ]) {
        return Outcome::usage(e);
    }
    // `--branch` (`plan-versions.md` §3.3): through the door only, never
    // activated, in dev. `--seed` comes with it.
    let branch = flags.named_value("--branch").map(str::to_string);
    if branch.is_none() && flags.named_value("--seed").is_some() {
        return Outcome::usage(
            "`--seed <file>` fills a new branch tenant, so it goes with `--branch <name>`\n".into(),
        );
    }
    if branch.is_some() {
        for clash in ["--no-activate", "--env", "--as", "--bump"] {
            if flags.has(clash) || flags.named.contains_key(clash) {
                return Outcome::usage(format!(
                    "`--branch` takes no `{clash}`: a branch's version is stored in dev and \
                     never activated, and serves the branch's own tenant alone\n"
                ));
            }
        }
        if flags.direct || crate::wire::requested(flags).is_none() {
            return Outcome::usage(
                "`--branch` goes through the door: drop `--direct` and give `--host <dev>`\n"
                    .into(),
            );
        }
    }
    // How long to wait for the nodes to serve what this activates
    // (`deploy_wait`). Read before anything is applied, so a bad value
    // refuses the command rather than a deploy half reported.
    let wait = match crate::deploy_wait::from_flags(flags) {
        Ok(w) => w,
        Err(e) => return Outcome::usage(format!("{e}\n")),
    };
    let Some(path) = flags.positional.first().cloned() else {
        return Outcome::usage("apply needs a program (a `.ordo` file or a directory)".into());
    };
    let src = match crate::Sources::read(std::path::Path::new(&path)) {
        Ok(s) => s,
        Err(e) => return Outcome::failed(format!("{e}\n")),
    };
    // The database this deployment uses: `--db`, else the one the
    // environment names. The refusal prints it in the command it suggests.
    let db = pool_config(flags).db;
    let activate = !flags.has("--no-activate");
    // The label is checked by the apply itself, on both paths, so the
    // refusal reads the same. The commit is read where the source lives.
    let label = flags.named_value("--label").map(str::to_string);

    // **17u: the endpoint, when one is named.** The whole difference is
    // which side of the wire compiles and applies — the rendering below is
    // the same function over the same value, so a deployment owner reads one
    // report whichever mode they ran in.
    if let Some(host) = door_unless_direct(flags) {
        if flags.named.contains_key("--as") {
            // `--as` is an ASSERTION, and this door does not take one. The
            // actor recorded over the wire is the principal the token
            // proved. Accepting the flag and ignoring it would put a string
            // in a deployment owner's command line that does not reach the audit
            // record it looks like it is writing.
            return Outcome::usage(
                "`--as` is an assertion, and `--host` does not take one: over the door the \
                 actor recorded in `$migrations` is the principal the bearer token proved.\n\
                 Drop `--as`, or drop `--host` and apply against the database.\n"
                    .into(),
            );
        }
        let host = match host {
            Ok(h) => h,
            Err(e) => return Outcome::usage(e),
        };
        // `--env <name>`: the deployment must have registered it and be
        // it, so an apply meant for dev cannot land on production. With no
        // name, it goes to dev: the first step of the chain (owner,
        // 2026-11-24), which a deployment that registered nothing is.
        let checked = match flags.named_value("--env") {
            Some(env) => check_environment(&host, flags, env).await,
            None => check_first_step(&host, flags).await,
        };
        if let Err(o) = checked {
            return o;
        }
        // Backend functions: each code file is read and hashed here, as the
        // local path does, and carried with the program. The door hashes
        // each again, refuses a mismatch, and stores it by hash. A program
        // the CLI cannot compile goes as it is: the door's refusal names
        // the error.
        let mut has_peer = false;
        let code = match crate::load_sources(&src) {
            Ok((schema, _)) => {
                has_peer = schema.calls_peers();
                match crate::function_code(std::path::Path::new(&path), &schema) {
                    Ok(c) => c,
                    Err(e) => return Outcome::failed(format!("REFUSED  {e}\n")),
                }
            }
            Err(_) => crate::FunctionCode::default(),
        };
        // A file with a `peer` block calls another deployment, which takes
        // this deployment's grantee key only once it is registered at the
        // identity service. The first apply registers it with the token it
        // holds; a later one finds it registered and does nothing (G9).
        let key_line = if has_peer {
            match crate::peers::ensure_registered(&host, flags).await {
                Ok(line) => line,
                Err(o) => return o,
            }
        } else {
            None
        };
        let provenance = ordo_host::versions::Provenance {
            label,
            git_commit: source_commit(std::path::Path::new(&path), &code),
        };
        let code = match crate::wire::code_param(&code) {
            Ok(c) => c,
            Err(e) => return Outcome::failed(format!("REFUSED  {e}\n")),
        };
        if let Some(branch) = &branch {
            return crate::branches::apply(
                &host,
                flags,
                branch,
                src.text(),
                code,
                &provenance,
                &path,
                &db,
            )
            .await;
        }
        let mut out = crate::wire::apply_over_the_wire(
            &host,
            flags,
            src.text(),
            code,
            activate,
            &provenance,
            &path,
            &db,
            wait,
        )
        .await;
        if let Some(line) = key_line {
            out.report = line + &out.report;
        }
        return out;
    }

    let actor = flags.named.get("--as").cloned().unwrap_or_else(|| {
        // Attribution, never authentication — the same rule `revert --as`
        // states. An unset one is recorded as such rather than guessed from
        // a shell variable an audit reader cannot check.
        UNATTRIBUTED_OWNER.to_string()
    });

    let (mut schema, registry) = match crate::load_sources(&src) {
        Ok(v) => v,
        Err(e) => return Outcome::failed(format!("{e}\n")),
    };
    let mut doc = match ordo_plan::artifact::program_artifact(&schema, &registry) {
        Ok(d) => d,
        Err(e) => return Outcome::failed(format!("artifact: {e}\n")),
    };
    // Backend functions: each code file is read, size-checked and hashed
    // into the manifest before the version is taken, so a change to the
    // code alone is a new version (plan-backend-functions.md §4.3).
    let code = match crate::function_code(std::path::Path::new(&path), &schema) {
        Ok(c) => c,
        Err(e) => return Outcome::failed(format!("REFUSED  {e}\n")),
    };
    if let Err(e) = ordo_plan::artifact::bind_function_code(&mut doc, &code.hashes) {
        return Outcome::failed(format!("REFUSED  {e}\n"));
    }
    let provenance = ordo_host::versions::Provenance {
        label,
        git_commit: source_commit(std::path::Path::new(&path), &code),
    };
    let (broken, notes) = ordo_host::apply_op::triage_errors(&doc, &schema, &registry);
    if !broken.is_empty() {
        return Outcome::failed(format!(
            "REFUSED  {}\n",
            ordo_host::apply_op::ApplyRefused::Broken { ops: broken }
        ));
    }
    let ddl = match ordo_schema::ddl_for(&schema) {
        Ok(d) => d,
        Err(e) => return Outcome::failed(format!("ddl: {e}\n")),
    };
    // Each external's setting, after the artifact and the DDL are taken, as
    // `Program::compile` does for the door's apply: a peer's door, a plain
    // external's schema swap (reported fix, federation e2e).
    if let Err(e) = ordo_exec::peer::resolve(&mut schema) {
        return Outcome::failed(format!("REFUSED  {e}\n"));
    }
    // What `apply_op::check_peer_blocks` checks: each `peer` block, and an
    // external read from a peer. Every peer is reached through its door.
    let calls_peers = schema.calls_peers();
    let program =
        ordo_host::schema_apply::Program::assemble(schema, doc, ddl, src.text().to_string());

    let pool = match connect(flags).await {
        Ok(p) => p,
        Err(o) => return o,
    };
    // A program that calls another deployment is checked against each
    // granter's grant here as through the door, with the client the host
    // would build (owner, 2026-11-30, ask 28). One that calls none needs
    // no client, so no custody or identity setting is read for it.
    let peers = if calls_peers {
        match direct_peer_client(flags, &pool).await {
            Ok(c) => Some(c),
            Err(o) => return o,
        }
    } else {
        None
    };
    // Dev by default: the database must be the first step of its chain,
    // as over the door ([`check_first_step`]).
    let chain = match ordo_host::environments::Environments::on(&pool)
        .chain()
        .await
    {
        Ok(c) => c,
        Err(e) => return Outcome::failed(format!("REFUSED  {e}\n")),
    };
    if let Some(env) = flags.named_value("--env") {
        if let Some(own) = chain.iter().find(|e| e.own) {
            if own.name != env {
                return Outcome::failed(format!(
                    "REFUSED  `--env {env}`, and this database is `{}`. Name the database \
                     that is `{env}`\n",
                    own.name
                ));
            }
        }
    } else if let Err(e) = ordo_host::environments::check_apply_target(&chain) {
        return Outcome::failed(format!("REFUSED  {e}\n"));
    }
    // The one body, called. `run_program` is `ordo_host::apply_op`'s, which
    // is the same function `std.deployment.apply` calls — see that module's
    // doc for why the sequence had to move out of this command before there
    // could be a door in front of it.
    // **One database, because that is what `--db` means.** The deployment owner
    // named a connection string; applying to whatever that database's
    // `$spacedb` happens to list would reach targets they did not name,
    // from a tool whose whole contract is "this database". The door path
    // (`std.deployment.apply`) carries the deployment's real resolver and
    // walks every target there, which is where T7's fleet walk belongs:
    // that caller is the deployment acting on itself.
    let pools: std::sync::Arc<dyn ordo_exec::route::PoolResolver> =
        std::sync::Arc::new(ordo_exec::route::SinglePool::new(pool.clone()));
    // The code goes in before the version that names it, so a node that
    // loads the version always finds its code.
    for bytes in code.files.values() {
        if let Err(e) = ordo_host::functions::store_code(&pool, bytes).await {
            return Outcome::failed(format!("REFUSED  storing function code: {e}\n"));
        }
    }
    match ordo_host::apply_op::run_program_with(
        &pool,
        pools.as_ref(),
        &program,
        notes,
        &actor,
        "ordo apply",
        activate,
        &provenance,
        peers.as_deref(),
    )
    .await
    {
        Ok(report) => {
            let out = render_apply(&report, &path, &db);
            match (wait, served_version(&report)) {
                (Some(limit), Some(version)) => {
                    match crate::deploy_wait::until_served(&version, limit, || {
                        crate::deploy_wait::look_in_database(&pool, &version)
                    })
                    .await
                    {
                        Ok(lines) => Outcome::ok(out + &lines),
                        Err(lines) => Outcome::failed(out + &lines),
                    }
                }
                _ => Outcome::ok(out),
            }
        }
        Err(refusal) => Outcome::failed(render_refusal(&refusal, &path, &db)),
    }
}

/// The client to other deployments' doors that `ordo apply --direct`
/// checks a `peer` block through: the one the host builds at boot
/// (`ordo_host::peer_client::for_deployment`), from the same settings. The
/// home space is `ORDO_SPACE`, custody is `ORDO_KEY_PROVIDER` and what it
/// reads, and the identity service and each granter are their `ORDO_IDENTITY_*`
/// and `ORDO_PEER_<NAME>_*` settings. A missing one is refused by name.
///
/// It does not register the grantee key: that takes a token for the
/// deployment's admin, which `ordo apply --host` holds. An unregistered key
/// is refused by the check, naming how to register it. `ordo peers key
/// --direct` prints the key from this same client, for the identity
/// service's admin to register.
pub(crate) async fn direct_peer_client(
    flags: &Flags,
    pool: &Pool,
) -> Result<std::sync::Arc<ordo_host::peer_client::PeerClient>, Outcome> {
    let refused = |e: String| {
        Outcome::failed(format!(
            "REFUSED  this program calls another deployment, so `--direct` checks its grant \
             as the host would, and {e}\n"
        ))
    };
    let home = match std::env::var("ORDO_SPACE") {
        Ok(v) if !v.trim().is_empty() => v.trim().to_string(),
        _ => {
            return Err(refused(
                "ORDO_SPACE is not set. Fix: set it to the deployment's own space, as the \
                 host has it"
                    .into(),
            ))
        }
    };
    let keys =
        ordo_host::runtime::direct_custody(&ordo_crypto::SpaceId(home.clone()), pool_config(flags))
            .map_err(|e| refused(format!("its custody is not open: {e}")))?;
    let now: std::sync::Arc<dyn Fn() -> u64 + Send + Sync> = std::sync::Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    });
    let built = ordo_host::peer_client::for_deployment(
        keys,
        &home,
        pool.clone(),
        std::sync::Arc::new(|k: &str| std::env::var(k).ok()),
        now,
    )
    .await
    .map_err(|e| refused(format!("the grantee key could not be derived: {e}")))?;
    if let Some(e) = built.warning {
        return Err(refused(format!(
            "the grantee key's version could not be read: {e}"
        )));
    }
    Ok(built.client)
}

/// The git commit of the source at `path`, for the version an apply
/// stores: `git rev-parse HEAD` where the source lives, with `-dirty` when
/// `git status --porcelain` shows the applied files (the source and its
/// functions' code) changed from it. `None` with no git or outside a
/// repository: nothing is recorded, and nothing is refused.
pub(crate) fn source_commit(path: &std::path::Path, code: &crate::FunctionCode) -> Option<String> {
    let path = path.canonicalize().ok()?;
    let dir = if path.is_dir() {
        path.clone()
    } else {
        path.parent()?.to_path_buf()
    };
    let git = |args: &[&std::ffi::OsStr]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let head = git(&["rev-parse".as_ref(), "HEAD".as_ref()])?;
    // A source under a repository's own ignore rules is not in its commit.
    let mut status: Vec<&std::ffi::OsStr> =
        vec!["status".as_ref(), "--porcelain".as_ref(), "--".as_ref()];
    let files: Vec<std::path::PathBuf> = std::iter::once(path.clone())
        .chain(code.files.keys().map(|k| dir.join(k)))
        .collect();
    status.extend(files.iter().map(|f| f.as_os_str()));
    let dirty = !git(&status)?.is_empty();
    ordo_host::versions::check_git_commit(&head).ok()?;
    Some(if dirty { format!("{head}-dirty") } else { head })
}

/// The version an apply made active, which is the one to wait for. `None`
/// for a staged apply, which changes nothing any node serves.
pub(crate) fn served_version(report: &ordo_host::apply_op::Report) -> Option<String> {
    use ordo_host::apply_op::Activation;
    match &report.activation {
        Activation::Switched { to, .. } => Some(to.clone()),
        Activation::AlreadyActive { version } => Some(version.clone()),
        // `ordo apply` returns when the rollout starts (§3.5); the rollout
        // moves the deployment, and `ordo rollout status` follows it.
        Activation::Staged | Activation::RolloutStarted { .. } => None,
    }
}

/// The apply's report, as a deployment owner reads it.
///
/// **The one renderer**, shared by the direct path and by `--host`, and
/// that is the mechanism behind 17u's promise that the two print the same
/// thing: they print the same `Report`. Two format strings kept in step by
/// hand would drift on the first refusal somebody added to one of them.
///
/// `path` and `db` are the caller's own facts rather than the report's —
/// the server does not know what the deployment owner called the file or the
/// database — so the remedies that name a command are built here.
pub(crate) fn render_apply(report: &ordo_host::apply_op::Report, path: &str, _db: &str) -> String {
    use ordo_host::apply_op::{Activation, SchemaOutcome, Stored};

    let mut out = String::new();
    for line in &report.notes {
        out.push_str(&format!("note       {line}\n"));
    }
    let mut behind: &[(String, String)] = &[];
    match &report.schema {
        SchemaOutcome::Created {
            tables,
            migration,
            event,
        } => out.push_str(&format!(
            "schema     created  ({tables} table(s) on an empty target; `$migrations` \
             #{migration}; {event})\n"
        )),
        SchemaOutcome::Migrated {
            changes,
            migration,
            event,
        } => {
            out.push_str(&format!(
                "schema     migrated  {} safe change(s) applied for you (`$migrations` \
                 #{migration}; {event}); turn this off with {}=off\n",
                changes.len(),
                ordo_host::schema_apply::SAFE_CHANGES_SETTING
            ));
            for (code, change) in changes {
                out.push_str(&format!("           {code:<3} {change}\n"));
            }
        }
        SchemaOutcome::Matches { pending: 0 } => out.push_str("schema     matches\n"),
        SchemaOutcome::Matches { pending } => out.push_str(&format!(
            "schema     matches  ({pending} drop(s) still live; the gate tolerates extra \
             objects, increment 5 contracts them)\n"
        )),
        SchemaOutcome::Behind { changes } => behind = changes,
        SchemaOutcome::Untouched => out.push_str(
            "schema     untouched  (a branch: the deployment's own database is not changed)\n",
        ),
    }
    let version = numbered(report.ordinal, &report.version);
    out.push_str(&match report.stored {
        Stored::Written => format!("stored     {version}\n"),
        Stored::AlreadyPresent => {
            format!("stored     {version}  (already present, byte-identical)\n")
        }
        Stored::Rebuilt => {
            format!("stored     {version}  (already present; this Ordo release built it anew)\n")
        }
        Stored::EditionMoved => format!(
            "stored     {version}  (already present; its source moved to a newer edition, \
             the same program)\n"
        ),
    });
    out.push_str(&provenance_lines(&report.provenance));
    if !behind.is_empty() {
        out.push_str(&format!(
            "schema     behind   {} change(s) the load gate would refuse on:\n",
            behind.len()
        ));
        for (code, change) in behind {
            out.push_str(&format!("           {code:<3} {change}\n"));
        }
    }
    match &report.activation {
        Activation::Staged if !behind.is_empty() => out.push_str(&format!(
            "activated  no  (--no-activate: staged; run `ordo evolve --from <serving> \
             --to {} --run --host <h>`, then activate)\n",
            report.version
        )),
        Activation::Staged if report.schema == SchemaOutcome::Untouched => out.push_str(
            "activated  no  (a branch's version serves its own tenant; the deployment still \
             points where it did)\n",
        ),
        Activation::Staged => out
            .push_str("activated  no  (--no-activate: the deployment still points where it did)\n"),
        Activation::Switched { from, to } => out.push_str(&format!(
            "activated  {to}  (was {})\nnodes      nudged on `{}`\n",
            from.as_deref().unwrap_or("nothing"),
            ordo_host::versions::DEPLOY_CHANNEL,
        )),
        Activation::AlreadyActive { version } => out.push_str(&format!(
            "activated  {version}  (already active; nothing re-pointed)\n"
        )),
        Activation::RolloutStarted {
            id,
            strategy,
            from,
            to,
        } => out.push_str(&format!(
            "activated  not yet: rollout {id} to {to} started ({strategy}, from {})\n\
             rollout    `ordo rollout status` follows it; `ordo rollout abort` stops it. \
             `ordo rollout set rollout.strategy all --reason \"...\"` makes the next apply \
             move every tenant at once\n",
            from.as_deref().unwrap_or("nothing"),
        )),
    }
    let t = &report.tenants;
    if t.advanced + t.current > 0 || !t.held.is_empty() {
        out.push_str(&format!(
            "tenants    {} brought to this version, {} already there, {} held closed\n",
            t.advanced,
            t.current,
            t.held.len()
        ));
        for (target, why) in &t.held {
            out.push_str(&format!("           held  {target}: {why}\n"));
        }
        if !t.held.is_empty() {
            out.push_str(
                "           a held tenant stays closed until its database is brought \
                 forward; the deployment retries the ones that were unreachable\n",
            );
        }
    }
    // The offer to remove landed `prev` marks (ruled 2026-10-04).
    for mark in &report.landed_prev {
        out.push_str(&format!(
            "{}`{mark}` has landed in every environment; the mark can go\n",
            crate::prev::LANDED
        ));
    }
    if !report.landed_prev.is_empty() {
        out.push_str(&format!(
            "           remove them with `ordo apply {path} --remove-landed-prev`\n"
        ));
    }
    out
}

/// A refusal, as a deployment owner reads it.
///
/// The same class words on both paths; the remedy that names a command is
/// built here, where the path and the database name are known.
pub(crate) fn render_refusal(
    refusal: &ordo_host::apply_op::ApplyRefused,
    path: &str,
    _db: &str,
) -> String {
    use ordo_host::apply_op::ApplyRefused;
    match refusal {
        ApplyRefused::NotActivated { version, changes } => {
            let mut out = format!(
                "schema     behind   {} change(s) the load gate would refuse on:\n",
                changes.len()
            );
            for (code, change) in changes {
                out.push_str(&format!("           {code:<3} {change}\n"));
            }
            out.push_str(&format!(
                "REFUSED  not activated: no node could load {version} over this database. \
                 These changes need your say, so they are not applied for you. Run\n         \
                 `ordo apply {path} --no-activate`, then `ordo evolve --from <serving> \
                 --to {version} --run --host <h>` to move the schema, \
                 then `ordo apply` again.\n         \
                 (Safe additive changes are applied by `ordo apply` itself; \
                 {} off would stop that too.)\n",
                ordo_host::schema_apply::SAFE_CHANGES_SETTING
            ));
            out
        }
        other => format!("REFUSED  {other}\n"),
    }
}

/// **`--env <name>`** on a command that targets a deployment: the name must
/// be registered there (the refusal names the command that registers it),
/// and must be the environment that deployment is.
pub(crate) async fn check_environment(
    host: &crate::wire::Host,
    flags: &Flags,
    env: &str,
) -> Result<(), Outcome> {
    let row = crate::wire::door_op(
        host,
        flags,
        ordo_host::deploy_ops::ENVIRONMENTS,
        serde_json::json!({ "name": env }),
        false,
    )
    .await?;
    let own = row["own"].as_str().unwrap_or("production");
    if own != env {
        return Err(Outcome::failed(format!(
            "REFUSED  `--env {env}`, and this deployment is `{own}`. Name the deployment \
             that is `{env}` with `--host`, or say this one is: `ordo environments set-own \
             {env} --reason \"...\"`\n"
        )));
    }
    Ok(())
}

/// **`ordo apply` with no environment named goes to dev** (owner,
/// 2026-11-24): the deployment must be the first step of its chain. A
/// deployment that registered nothing is its own first step, so it applies
/// as it always did. A later step is refused, naming the first step's
/// address when the deployment records it
/// ([`ordo_host::environments::check_apply_target`]).
pub(crate) async fn check_first_step(
    host: &crate::wire::Host,
    flags: &Flags,
) -> Result<(), Outcome> {
    let row = crate::wire::door_op(
        host,
        flags,
        ordo_host::deploy_ops::ENVIRONMENTS,
        serde_json::json!({}),
        false,
    )
    .await?;
    let chain = ordo_host::deploy_ops::chain_from_json(&row);
    ordo_host::environments::check_apply_target(&chain)
        .map_err(|e| Outcome::failed(format!("REFUSED  {e}\n")))
}
