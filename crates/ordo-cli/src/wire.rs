//! 17u — the CLI talking to a deployment instead of to its database.
//!
//! The owner: *"CLI should interact with the endpoint, should be adjusted
//! with a flag."* The deployment surface was written when there was no
//! server, so every command reaches into Postgres directly, which is why
//! deploying to the cluster needs database credentials in whatever runs the
//! CLI. With a server, the ordinary path is the door.
//!
//! # Which commands move, and which must not
//!
//! `apply` moves, because 18l gave it a door. The ruling names what stays
//! on the database and why: **custody init, chain verification, revert**
//! must work when the door does not. A deployment owner reaching for `ordo verify`
//! is very often reaching for it *because* the engine is refusing requests,
//! and a verification that can only be performed by the thing under
//! suspicion is not a verification. `ordo keys init` is sharper still: it
//! exists precisely because a deployment will not mint custody for a space
//! it was merely told about, and a running server is the thing that cannot
//! boot without the custody this command creates.
//!
//! `ordo space create` (17aa piece 3, `std.space.create`) never had a
//! database mode to fall back to, so there is no `--host`-decides-the-mode
//! branch the way `apply` has one: `tenant_ops.rs`'s module doc states the
//! ruling. Minting a tenant is the deployment's act, gated the way every
//! platform op is, and the CLI reaching a database directly to write a
//! founding member row would be a second way to do what the door already
//! does under a lock. This module's `--host`/`--token`/`--space`
//! resolution, the bearer-token story and the refusal rendering are the
//! same ones `apply --host` uses; only the body and the op path differ.
//!
//! # The host, and the scheme
//!
//! `--host`, or `ORDO_HOST`. There is no default: with neither, a command
//! that needs a host refuses and names both. A **bare host gets `https`**, and that is a deliberate
//! departure from the blob store's endpoint parser and the shared door
//! client's `DoorUrl::parse`, which refuse a schemeless endpoint rather than defaulting it. The two are answering
//! different questions and the difference is who typed the string:
//!
//! - A blob endpoint is *configuration*, set once by whoever stood the
//!   deployment up, and the case that matters there is a config that meant
//!   `http` for a local gateway — silently upgrading it produces a TLS
//!   handshake against a plaintext port, the least legible error in the set.
//! - A `--host` is typed by a deployment owner at a shell, and the default it
//!   overrides is a bare public hostname. Refusing `--host ordo.example.com`
//!   for want of a scheme would be a refusal with nothing to learn from,
//!   and plaintext by default is the one wrong answer here: this request
//!   carries a bearer token that can replace the deployment's program.
//!
//! So `http` must be **spelled**, which is exactly what addressing a local
//! `ordo dev` looks like: `--host http://127.0.0.1:4000`. `ordo dev`
//! serves plaintext on `ORDO_DEV_ADDR` (default `127.0.0.1:4000`) and has
//! no certificate, so there is nothing to default to.
//!
//! # The HTTP client
//!
//! The one door client, `ordo_door_client::DoorClient`, shared with the
//! console, the step door and the peer client (AGENTS.md rule 9; owner
//! 2026-12-05). Every failure is its typed `DoorError`, rendered for a
//! person in one place here ([`door_failure`]). One connection per
//! request, no redirects, no HTTP/2, no decompression, rustls for TLS.
//!
//! A call has **no time limit** unless one is set, as before the shared
//! client: an apply or an import takes as long as it takes. `--door-timeout-secs
//! <n>` ([`DOOR_TIMEOUT_FLAG`]), or `ORDO_DOOR_TIMEOUT_SECS`, bounds each
//! call on any command that takes `--host`; a call past it says which
//! setting moves it. The answer read is capped at 4 MiB.
//!
//! # The token
//!
//! Since identity step 5, `--token` and `ORDO_TOKEN` are the first two of
//! four sources: a machine key and the session `ordo login` stored come
//! after them ([`crate::signin`]). The deployment person's token from the
//! identity service is the ordinary case now. The text below is the raw
//! token's story, which still holds.
//!
//! `--token`, or `ORDO_TOKEN`. It is an ordinary **bearer token from the
//! deployment's own sign-in**, which is the whole point of "use what the
//! door already accepts": there is no deployment owner credential, no API key and
//! no second notion of an administrator with its own secret. A deployment owner
//! gets one by signing in as a principal who is an owner of the
//! deployment's own space:
//!
//! ```text
//! curl -s https://deploy.example.com/auth/begin \
//!   -H 'content-type: application/json' \
//!   -d '{"method":"password","identifier":"you@example.com"}'
//! curl -s https://deploy.example.com/auth/complete \
//!   -H 'content-type: application/json' \
//!   -d '{"challenge":"…","password":"…"}'      # → {"token":"…"}
//! export ORDO_TOKEN=…
//! ```
//!
//! Two properties of that token decide what this mode can do, and both are
//! the door's rather than this module's:
//!
//! - **It carries presence.** `std.deployment.apply` is step-up gated like
//!   every platform op, so a token minted without a fresh presence claim is
//!   refused. A sign-in produces one; `/auth/refresh` continues it.
//! - **It cannot be a capability token.** §5 pins that a capability token
//!   can never satisfy step-up, so no third-party client and no delegated
//!   agent can apply a schema however its allowlist reads. That is the
//!   mechanism, not a policy this module implements.
//!
//! # What is asserted, and what is not
//!
//! `--as` is refused in this mode. On the database path it is an assertion
//! a deployment owner holding credentials makes about themselves; over the door
//! the actor written into `$migrations` is the principal
//! `IdentityAccess::check` proved. Taking the flag and ignoring it would
//! put a string in a command line that does not reach the audit record it
//! looks like it is writing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ordo_door_client::{DoorClient, DoorError, DoorRequest, DoorUrl};
use serde_json::{json, Value};

use crate::deployment::{Flags, Outcome};

/// The host an empty `--host` selects: the address `ordo dev` serves on.
/// Local until the project has a public domain (owner, 2026-10-31).
pub const DEFAULT_HOST: &str = "http://127.0.0.1:4000";

/// The environment variable `--host` overrides, spelled like the rest of
/// the deployment surface's (`ORDO_PG_HOST`, `ORDO_MASTER_KEY`,
/// `ORDO_CHECKPOINT_KEY_ID`).
pub const HOST_ENV: &str = "ORDO_HOST";
/// The bearer token `--token` overrides.
pub const TOKEN_ENV: &str = "ORDO_TOKEN";
/// The space the op is bound to, when `--space` is not given.
pub const SPACE_ENV: &str = "ORDO_SPACE";

/// The flag that bounds each call to the door, in whole seconds from 1.
/// Unset, with [`DOOR_TIMEOUT_ENV`] unset too, a call has no bound: an
/// apply waits for another apply's lock and runs its schema changes, and an
/// import loads a whole bundle, and neither has a length this tool can know.
pub const DOOR_TIMEOUT_FLAG: &str = "--door-timeout-secs";
/// The environment form of [`DOOR_TIMEOUT_FLAG`].
pub const DOOR_TIMEOUT_ENV: &str = "ORDO_DOOR_TIMEOUT_SECS";

/// The flag that sets the most bytes one door answer may carry.
pub const DOOR_MAX_ANSWER_FLAG: &str = "--door-max-answer-bytes";
/// The environment form of [`DOOR_MAX_ANSWER_FLAG`].
pub const DOOR_MAX_ANSWER_ENV: &str = "ORDO_DOOR_MAX_ANSWER_BYTES";
/// 4 MiB, 64 KiB to 1 GiB. Below 64 KiB a program or a list no longer
/// fits; above 1 GiB the cap no longer protects this process's memory.
pub const DOOR_MAX_ANSWER_BYTES: (u64, u64, u64) = (4 * 1024 * 1024, 64 * 1024, 1 << 30);

/// The most bytes one door answer may carry: the flag, then the
/// environment, else the default.
fn door_max_answer_from(flag: Option<&str>, env: Option<String>) -> Result<usize, String> {
    let (default, min, max) = DOOR_MAX_ANSWER_BYTES;
    let (raw, from) = match flag {
        Some(v) => (v.to_string(), DOOR_MAX_ANSWER_FLAG),
        None => match env.filter(|v| !v.trim().is_empty()) {
            Some(v) => (v, DOOR_MAX_ANSWER_ENV),
            None => return Ok(default as usize),
        },
    };
    match raw.trim().parse::<u64>() {
        Ok(n) if (min..=max).contains(&n) => Ok(n as usize),
        _ => Err(format!(
            "{from} `{raw}` is not a whole number of bytes from {min} to {max}; set \
             {DOOR_MAX_ANSWER_FLAG} or {DOOR_MAX_ANSWER_ENV} to one, or leave both unset \
             for {default}"
        )),
    }
}

/// The bound on each door call: the flag, then the environment, else none.
fn door_timeout_from(flag: Option<&str>, env: Option<String>) -> Result<Option<Duration>, String> {
    let (raw, from) = match flag {
        Some(v) => (v.to_string(), DOOR_TIMEOUT_FLAG),
        None => match env.filter(|v| !v.trim().is_empty()) {
            Some(v) => (v, DOOR_TIMEOUT_ENV),
            None => return Ok(None),
        },
    };
    match raw.trim().parse::<u64>() {
        Ok(secs) if secs >= 1 => Ok(Some(Duration::from_secs(secs))),
        _ => Err(format!(
            "{from} `{raw}` is not a whole number of seconds from 1; leave it and \
             {} unset for no limit",
            if from == DOOR_TIMEOUT_FLAG {
                DOOR_TIMEOUT_ENV
            } else {
                DOOR_TIMEOUT_FLAG
            }
        )),
    }
}

/// Where the deployment is, and how long a call to it may take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Host {
    pub url: DoorUrl,
    /// [`DOOR_TIMEOUT_FLAG`]; `None` is no bound.
    pub timeout: Option<Duration>,
    /// [`DOOR_MAX_ANSWER_FLAG`], in bytes.
    pub max_answer: usize,
}

impl Host {
    /// `https://h[:p]`, `http://h[:p]`, or a bare `h[:p]`, which gets
    /// `https`. See the module doc for why a bare host defaults here. A
    /// path is refused: the op path is the client's.
    pub fn parse(s: &str) -> Result<Host, String> {
        let s = s.trim();
        let with_scheme = if s.contains("://") {
            s.to_string()
        } else {
            format!("https://{s}")
        };
        let url = DoorUrl::parse(&with_scheme).map_err(|e| format!("--host: {e}"))?;
        if !url.prefix.is_empty() {
            return Err(format!(
                "--host: `{with_scheme}` has a path; give the host and an optional port \
                 alone, as the op path is the client's"
            ));
        }
        Ok(Host {
            url,
            timeout: None,
            max_answer: DOOR_MAX_ANSWER_BYTES.0 as usize,
        })
    }

    pub fn url(&self, path: &str) -> String {
        self.url.url(path)
    }

    /// The one door client, to this host.
    pub fn client(&self) -> DoorClient {
        DoorClient::new(self.url.clone()).with_max_answer(self.max_answer)
    }

    /// A request to this host, bounded by [`DOOR_TIMEOUT_FLAG`] or not.
    fn request<'a>(&self, r: DoorRequest<'a>) -> DoorRequest<'a> {
        r.timeout_or_none(self.timeout)
    }
}

/// What kept a call from being answered, as a person reads it. A call that
/// ran past its bound names the setting that moves the bound.
pub(crate) fn not_answered(e: &DoorError) -> String {
    match e {
        DoorError::TimedOut { .. } => format!(
            "{e}; wait longer with {DOOR_TIMEOUT_FLAG} <n> or {DOOR_TIMEOUT_ENV}, or unset \
             both for no limit"
        ),
        DoorError::TooLarge { max, .. } => format!(
            "{e}; read more with {DOOR_MAX_ANSWER_FLAG} <n> or {DOOR_MAX_ANSWER_ENV} (now {max} \
             bytes)"
        ),
        _ => e.to_string(),
    }
}

/// A failed door call, as a person reads it: the door's own refusal as its
/// class and message (with what to run next, when a person fixes it
/// alone), or what kept the call from being answered.
pub(crate) fn door_failure(e: &DoorError) -> Outcome {
    let Some(status) = e.status().filter(|_| e.answered()) else {
        return Outcome::failed(format!("REFUSED  {}\n", not_answered(e)));
    };
    let message = e.door_message().unwrap_or("");
    Outcome::failed(match e.door_code() {
        Some(code) => {
            let mut out = format!("REFUSED  [{code}] {message}\n");
            if let Some(next) = door_next(code) {
                out.push_str(&format!("         next: {next}\n"));
            }
            out
        }
        None => format!("REFUSED  {status}: {message}\n"),
    })
}

/// Did this invocation ask for the door?
///
/// `Some` when `--host` was given or `ORDO_HOST` is set. `None` is the
/// database path, which stays the default: a deployment owner who has always run
/// `ordo apply --db …` must not start talking to a public hostname because
/// a flag grew a default. An empty `--host` selects [`DEFAULT_HOST`].
pub fn requested(flags: &Flags) -> Option<Result<Host, String>> {
    let raw = flags
        .named_value("--host")
        .map(str::to_string)
        .or_else(|| {
            std::env::var(HOST_ENV)
                .ok()
                .filter(|v| !v.trim().is_empty())
        })?;
    let raw = if raw.trim().is_empty() {
        DEFAULT_HOST.to_string()
    } else {
        raw
    };
    Some(Host::parse(&raw).and_then(|mut host| {
        host.timeout = door_timeout_from(
            flags.named_value(DOOR_TIMEOUT_FLAG),
            std::env::var(DOOR_TIMEOUT_ENV).ok(),
        )?;
        host.max_answer = door_max_answer_from(
            flags.named_value(DOOR_MAX_ANSWER_FLAG),
            std::env::var(DOOR_MAX_ANSWER_ENV).ok(),
        )?;
        Ok(host)
    }))
}

/// The bearer token, or the refusal that says how to get one.
///
/// `--token`, then `ORDO_TOKEN`, then a machine key (`ORDO_MACHINE_KEY` or
/// `ORDO_MACHINE_KEY_FILE`, with `ORDO_IDENTITY_URL`), then the session
/// `ordo login` stored. See [`crate::signin`].
pub(crate) async fn token(flags: &Flags) -> Result<String, String> {
    let ctx = flags.sign_in_ctx();
    crate::signin::credential(&ctx, flags.named_value("--token"), None)
        .await
        .map(|c| c.token)
        .map_err(|e| e.render())
}

/// The space the op binds. The deployment's own, the only space
/// `std.deployment.apply` and `std.space.create` answer in, shared by
/// every door command this module has, because both are `owner_only` and
/// narrower still: check 3 of each op's own gate refuses any space but the
/// deployment's own.
fn space(flags: &Flags) -> Result<String, String> {
    flags
        .named_value("--space")
        .map(str::to_string)
        .or_else(home_from_env)
        .ok_or_else(|| {
            format!(
                "talking to the door names the deployment's OWN space: `--space <s>` or \
                 {SPACE_ENV}.\nIt is the space the binary was configured with, not a tenant's \
                 — the op refuses any other,\nbecause owning a space you were given is not \
                 owning the deployment that serves it.\n"
            )
        })
}

/// The deployment's own space as [`SPACE_ENV`] names it.
pub(crate) fn home_from_env() -> Option<String> {
    std::env::var(SPACE_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())
}

/// `ordo apply --host …`: POST the program, render what comes back.
/// The `code` parameter of `std.deployment.apply`
/// ([`ordo_host::apply_op::CodeFiles`]): each code file's hash and text,
/// as JSON text. `None` for a program with no functions, so its request is
/// what it was before functions existed.
pub fn code_param(code: &crate::FunctionCode) -> Result<Option<String>, String> {
    if code.files.is_empty() {
        return Ok(None);
    }
    let mut files = ordo_host::apply_op::CodeFiles::new();
    for (path, bytes) in &code.files {
        let text = String::from_utf8(bytes.clone())
            .map_err(|_| format!("`{path}` is not UTF-8 text: bundle it as one ES module"))?;
        let hash = code.hashes.get(path).cloned().unwrap_or_default();
        files.insert(path.clone(), ordo_host::apply_op::CodeFile { hash, text });
    }
    let text = ordo_host::apply_op::code_text(&files);
    let max = ordo_host::apply_op::MAX_DOOR_CODE;
    if text.chars().count() > max {
        return Err(format!(
            "the functions' code is {} characters, and an apply over `--host` carries at \
             most {max}. Apply it with `--db`, which takes each file up to {} bytes",
            text.chars().count(),
            ordo_host::functions::MAX_CODE_BYTES
        ));
    }
    Ok(Some(text))
}

#[allow(clippy::too_many_arguments)]
pub async fn apply_over_the_wire(
    host: &Host,
    flags: &Flags,
    source: &str,
    code: Option<String>,
    activate: bool,
    provenance: &ordo_host::versions::Provenance,
    path: &str,
    db: &str,
    wait: Option<std::time::Duration>,
) -> Outcome {
    let token = match token(flags).await {
        Ok(t) => t,
        Err(e) => return Outcome::usage(e),
    };
    let space = match space(flags) {
        Ok(s) => s,
        Err(e) => return Outcome::usage(e),
    };
    // The envelope the door reads: the op's parameters at the top level,
    // `$space` beside them. `activate` is sent explicitly rather than
    // omitted when true, so the request says what it means and a default
    // that ever moved would not silently change what a stored script does.
    let mut body = json!({
        "$space": space,
        "program": source,
        "activate": activate,
    });
    if let Some(code) = code {
        body["code"] = Value::String(code);
    }
    if let Some(label) = &provenance.label {
        body["label"] = Value::String(label.clone());
    }
    if let Some(commit) = &provenance.git_commit {
        body["gitCommit"] = Value::String(commit.clone());
    }

    let value = match post_touching(
        host,
        &format!("/op/{}", ordo_host::apply_op::APPLY),
        flags,
        &token,
        &space,
        &body,
        // `std.deployment.apply` does not require the header, and this does
        // not start sending one: an apply is idempotent by its own content
        // (the artifact is stored under its version hash and activation is
        // a re-point), so a key would add a replay cache to a path that
        // already converges, and changing that is not this increment's.
        None,
        "",
    )
    .await
    {
        Ok(v) => v,
        Err(o) => return o,
    };

    let row = match value["rows"].as_array().and_then(|r| r.first()) {
        Some(row) => row,
        None => {
            return Outcome::failed(format!(
                "REFUSED  the deployment answered with no result row: {value}\n"
            ))
        }
    };
    match ordo_host::apply_op::Report::from_json(row) {
        // The same renderer the direct path uses, over the same value. See
        // `deployment::render_apply`.
        Ok(report) => {
            let out = crate::deployment::render_apply(&report, path, db);
            match (wait, crate::deployment::served_version(&report)) {
                (Some(limit), Some(version)) => {
                    let ask = format!("/health/deploy?version={version}");
                    // A door that has no `/health/deploy` (one built before it,
                    // or a test door without it) cannot say when it serves the
                    // version, so there is nothing to wait on.
                    if let Err(e) = get(host, flags, &ask, None).await {
                        if e.status() == Some(404) {
                            return Outcome::ok(
                            out + "waited   not at all: this door has no /health/deploy, so it cannot say when it serves the version\n",
                        );
                        }
                    }
                    let signing = AtomicBool::new(true);
                    let signing = &signing;
                    match crate::deploy_wait::until_served(&version, limit, || {
                        let ask = ask.clone();
                        async move {
                            let body =
                                look_at_deploy(host, flags, &ask, signing)
                                    .await
                                    .map_err(|e| match e.status() {
                                        Some(status) if e.answered() => {
                                            format!("{} answered {status}", host.url(&ask))
                                        }
                                        _ => not_answered(&e),
                                    })?;
                            Ok(crate::deploy_wait::seen_from_status(&body))
                        }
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
        Err(e) => Outcome::failed(format!("REFUSED  {e}\n")),
    }
}

/// One look at `/health/deploy`, signed while `signing`: the door names the
/// nodes to the deployment owner only. The token is taken on each look, as a
/// wait can outlast it. The door answers a token it does not take as it
/// answers no token, and records each one, so when no other key's token
/// changes that answer, or none can be had, the rest of the wait is unsigned.
async fn look_at_deploy(
    host: &Host,
    flags: &Flags,
    ask: &str,
    signing: &AtomicBool,
) -> Result<Value, DoorError> {
    let token = if signing.load(Ordering::Relaxed) {
        let found = tokio::time::timeout(crate::signin::RENEW_WAIT, token(flags)).await;
        let found = found.ok().and_then(Result::ok);
        signing.store(found.is_some(), Ordering::Relaxed);
        found
    } else {
        None
    };
    let body = get(host, flags, ask, token.as_deref()).await?;
    let Some(sent) = token.filter(|_| body["nodes"].is_null()) else {
        return Ok(body);
    };
    if let Some(new) = signed_by_another_key(flags, &sent).await {
        let body = get(host, flags, ask, Some(&new)).await?;
        if !body["nodes"].is_null() {
            return Ok(body);
        }
    }
    signing.store(false, Ordering::Relaxed);
    Ok(body)
}

/// `GET /health/deploy`, with the caller's token when there is one.
async fn get(
    host: &Host,
    flags: &Flags,
    path: &str,
    token: Option<&str>,
) -> Result<Value, DoorError> {
    let mut asked = DoorRequest::get(path);
    asked.bearer = token;
    send_signed(flags, host.client(), host.request(asked)).await
}

/// What to do about a door refusal, for the classes a person signed in
/// with `ordo login` fixes alone. Every class here is in the wire
/// inventory (`api-engine-design.md`); a test holds that.
pub(crate) const DOOR_HINTS: &[(&str, &str)] = &[
    (
        "presence_required",
        "run `ordo login --touch`, then run this again",
    ),
    (
        "access_denied",
        "if your sign-in ended, run `ordo login`; otherwise ask an admin of this deployment",
    ),
];

fn door_next(code: &str) -> Option<&'static str> {
    DOOR_HINTS.iter().find(|(c, _)| *c == code).map(|(_, n)| *n)
}

/// `ordo space create --host …`: POST `$name`/`$owner` to `std.space.create`
/// and print the minted tenant.
///
/// # Why this has no `apply_over_the_wire`-style database twin
///
/// `apply` has two modes because it had one first: a direct path that
/// opened Postgres, and 18l gave it a door later. `std.space.create` was
/// born with only the door, per `tenant_ops.rs`'s module doc ("a tenant
/// comes into being through a call at the door"), so there is nothing for
/// this function to fall back to and no `requested()`-is-`None` case that
/// means "use the database instead". `None` here is a usage error.
///
/// # What the caller supplies, and what comes back
///
/// `--name` and `--owner` are the op's whole input; `--host`, `--token`
/// and `--space` are the same three every door command in this module
/// takes, resolved the same way. The op mints the space id, so there is
/// nothing to mint client-side and nothing to retry with a different id on
/// a network failure. A caller who is unsure whether a create landed
/// re-runs `ordo space create` and gets a second tenant, which is why the
/// printed id is the one thing worth reading twice.
pub async fn create_space_over_the_wire(flags: &Flags) -> Outcome {
    let host = match requested(flags) {
        Some(Ok(h)) => h,
        Some(Err(e)) => return Outcome::usage(e),
        None => {
            return Outcome::usage(format!(
                "`ordo space create` has no database mode: `--host <h>` or {HOST_ENV} is \
                 required.\nMinting a tenant mints custody, writes a founding owner, and \
                 tells every replica to rebuild\nits access engine. A tool holding a \
                 database password could do the first two and\nnot the third, so this one \
                 is the deployment's act and there is no local path to it.\n"
            ));
        }
    };
    let token = match token(flags).await {
        Ok(t) => t,
        Err(e) => return Outcome::usage(e),
    };
    let space = match space(flags) {
        Ok(s) => s,
        Err(e) => return Outcome::usage(e),
    };
    let name = match flags.require("--name") {
        Ok(n) => n.to_string(),
        Err(e) => return Outcome::usage(e),
    };
    let owner = match flags.require("--owner") {
        Ok(o) => o.to_string(),
        Err(e) => return Outcome::usage(e),
    };

    let body = json!({
        "$space": space,
        "name": name,
        "owner": owner,
    });

    // **`std.space.create` requires an `Idempotency-Key`** (`bootstrap.md`
    // §2 item 44), because its effect reaches outside the database it writes
    // to: a repeat mints a second KMS key and a second database, answers with
    // the second tenant's id, and leaves the first for somebody to find by
    // reading the cluster.
    //
    // Minted per invocation unless `--idempotency-key` pins it, and the key
    // used is **printed**, which is the point of the flag: a run that dies
    // after the door accepted it leaves a deployment owner unable to tell "no tenant
    // was made" from "a tenant was made and I did not see the answer". Re-run
    // with the same key and the door replays the first answer instead of
    // building a second tenant.
    let key = match flags.named.get("--idempotency-key") {
        Some(k) => k.clone(),
        None => format!(
            "ordo-space-create-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        ),
    };

    let op_path = format!("/op/{}", ordo_host::tenant_ops::CREATE);
    // **The key is printed on the failure**, which is the case it is for.
    // A transport error leaves a deployment owner unable to tell "the door never
    // saw it" from "the door built a tenant and the answer was lost", and
    // those need opposite next steps. Re-running with this key settles it
    // without risking a second tenant.
    let unanswered = format!(
        "re-run with --idempotency-key {key} to learn whether this one landed, rather \
         than building a second tenant"
    );
    let value = match post_touching(
        &host,
        &op_path,
        flags,
        &token,
        &space,
        &body,
        Some(&key),
        &unanswered,
    )
    .await
    {
        Ok(v) => v,
        Err(o) => return o,
    };

    let row = match value["rows"].as_array().and_then(|r| r.first()) {
        Some(row) => row,
        None => {
            return Outcome::failed(format!(
                "REFUSED  the deployment answered with no result row: {value}\n"
            ))
        }
    };
    render_created(row)
}

/// The created tenant, as a deployment owner reads it.
///
/// `reachable` carries the one thing a caller cannot otherwise tell.
/// `tenant_ops.rs`'s module doc says why the op has to be honest about it,
/// so this is the one field with two shapes rather than a string: `true`
/// once every replica has rebuilt its door, or `{at, why}` when the
/// announce did not land and the tenant waits for a restart.
fn render_created(row: &Value) -> Outcome {
    let space = row["space"].as_str().unwrap_or("?");
    let name = row["name"].as_str().unwrap_or("?");
    let owner = row["owner"].as_str().unwrap_or("?");
    let mut out = format!("space      {space}\nname       {name}\nowner      {owner}\n");
    match &row["reachable"] {
        Value::Bool(true) => {
            out.push_str("reachable  now        every replica has rebuilt its door\n")
        }
        Value::Object(o) => {
            let why = o
                .get("why")
                .and_then(Value::as_str)
                .unwrap_or("the announce did not say");
            out.push_str(&format!(
                "reachable  at next restart  (the door was not rebuilt live: {why})\n"
            ));
        }
        other => out.push_str(&format!("reachable  {other}\n")),
    }
    Outcome::ok(out)
}

/// `GET path` for a route that answers one JSON record a line (`/usage`),
/// as whoever is signed in.
pub(crate) async fn get_lines(
    host: &Host,
    flags: &Flags,
    path: &str,
) -> Result<Vec<Value>, Outcome> {
    let token = token(flags).await.map_err(Outcome::usage)?;
    let mut asked = DoorRequest::get(path).bearer(&token);
    asked.lines = true;
    match send_signed(flags, host.client(), host.request(asked)).await {
        Ok(Value::Array(records)) => Ok(records),
        Ok(_) => Ok(Vec::new()),
        Err(e) => Err(door_failure(&e)),
    }
}

/// **The one way a call with the caller's token goes to the door.**
///
/// The door answers a token whose key is retired as it answers a missing
/// permission, `access_denied`, so the key id tells them apart: the session
/// is asked for a new token ([`crate::signin::renewed_token`]), and only
/// one signed by another key sends the call once more. The same key would
/// be the same answer.
///
/// Sending again repeats nothing: the door refuses the token at its access
/// check, before it reserves the `Idempotency-Key` or runs the op.
async fn send_signed(
    flags: &Flags,
    client: DoorClient,
    request: DoorRequest<'_>,
) -> Result<Value, DoorError> {
    let refused = match client.send(request.clone()).await {
        Err(e) if e.door_code() == Some("access_denied") => e,
        other => return other,
    };
    let Some(sent) = request.bearer else {
        return Err(refused);
    };
    match signed_by_another_key(flags, sent).await {
        Some(new) => {
            let mut again = request.clone();
            again.bearer = Some(&new);
            client.send(again).await
        }
        None => Err(refused),
    }
}

/// A token from the session signed by another key than `sent`, if the
/// session gives one.
async fn signed_by_another_key(flags: &Flags, sent: &str) -> Option<String> {
    let ctx = flags.sign_in_ctx();
    crate::signin::renewed_token(&ctx, flags.named_value("--token"), None, sent)
        .await
        .filter(|new| crate::signin::key_id_of(new) != crate::signin::key_id_of(sent))
}

/// A read op through the door, bound to `space`: a read answers only as a
/// `GET`. A failure is rendered for a person ([`door_failure`]).
async fn get_json_in(
    host: &Host,
    flags: &Flags,
    path: &str,
    token: &str,
    space: &str,
) -> Result<Value, Outcome> {
    let asked = DoorRequest::get(path).bearer(token).space(space);
    send_signed(flags, host.client(), host.request(asked))
        .await
        .map_err(|e| door_failure(&e))
}

/// One `POST` through the door, and on `presence_required` at a terminal
/// with a session token, the `--touch` flow and the same call once more
/// ([`crate::signin::touch_if_interactive`]). Anywhere else the refusal is
/// returned as it came, and its hint says what to run.
///
/// `idempotency` is `Some` for an op that requires the header
/// (`OpSpec::requires_idempotency_key`: `std.space.create` is the only one)
/// and for any caller that wants a retry to replay rather than repeat.
/// `unanswered` is a line added when the door gave no answer at all, so a
/// person knows whether running it again is safe; empty for none.
#[allow(clippy::too_many_arguments)]
async fn post_touching(
    host: &Host,
    path: &str,
    flags: &Flags,
    token: &str,
    space: &str,
    body: &Value,
    idempotency: Option<&str>,
    unanswered: &str,
) -> Result<Value, Outcome> {
    let failed = |e: DoorError| {
        if e.answered() || unanswered.is_empty() {
            door_failure(&e)
        } else {
            Outcome::failed(format!(
                "REFUSED  {}\n         {unanswered}\n",
                not_answered(&e)
            ))
        }
    };
    let first: DoorError = match post(host, flags, path, token, space, body, idempotency).await {
        Ok(v) => return Ok(v),
        Err(e) => e,
    };
    if first.status() != Some(403) || first.door_code() != Some("presence_required") {
        return Err(failed(first));
    }
    let ctx = flags.sign_in_ctx();
    match crate::signin::touch_if_interactive(&ctx, flags.named_value("--token"), None).await {
        Ok(true) => {
            let token = self::token(flags).await.map_err(Outcome::usage)?;
            post(host, flags, path, &token, space, body, idempotency)
                .await
                .map_err(failed)
        }
        Ok(false) => Err(failed(first)),
        Err(e) => Err(Outcome::failed(format!(
            "REFUSED  {}\n",
            e.render().trim_end()
        ))),
    }
}

/// One `POST`: the space is sent as a header as well as carried in the
/// body. The door refuses the two disagreeing (`missing_space`), which is
/// the check that catches a client that built one of them wrong.
async fn post(
    host: &Host,
    flags: &Flags,
    path: &str,
    token: &str,
    space: &str,
    body: &Value,
    idempotency: Option<&str>,
) -> Result<Value, DoorError> {
    let client = match idempotency {
        Some(key) => host.client().with_idempotency_key(key),
        None => host.client(),
    };
    let asked = DoorRequest::post(path, body).bearer(token).space(space);
    send_signed(flags, client, host.request(asked)).await
}

/// `ordo import --bundle <b> --name <n> --host <h> --token <t> --space <s>`:
/// load a staged bundle through `std.space.import`.
///
/// **No database mode, and here the reason is custody rather than
/// announcement.** `space create`'s doc says a tool holding a database
/// password could mint the keys and not tell the replicas. An import's
/// version of that is sharper: every sealed field in the bundle has to be
/// re-sealed under the destination space's key, and a CLI has no way to hold
/// one. That is 17y finding 1 in one sentence, and it is why the engine sat
/// unreachable from the day it was built: *an import that cannot seal cannot
/// write a sealed field*. The deployment holds custody, so the deployment
/// runs the import and this command asks it to.
pub async fn import_over_the_wire(flags: &Flags) -> Outcome {
    let host = match requested(flags) {
        Some(Ok(h)) => h,
        Some(Err(e)) => return Outcome::usage(e),
        None => {
            return Outcome::usage(format!(
                "`ordo import` has no database mode: `--host <h>` or {HOST_ENV} is \
                 required.\nEvery sealed field in a bundle is re-sealed under the \
                 destination space's key, and this\ntool has no way to hold one. The \
                 deployment does, so the import is the deployment's act.\n"
            ));
        }
    };
    let token = match token(flags).await {
        Ok(t) => t,
        Err(e) => return Outcome::usage(e),
    };
    let space = match space(flags) {
        Ok(s) => s,
        Err(e) => return Outcome::usage(e),
    };
    let bundle = match flags.require("--bundle") {
        Ok(b) => b.to_string(),
        Err(e) => return Outcome::usage(e),
    };
    // Defaulted to the bundle's own name, which is the common case and is
    // still explicit in the report. Two runs naming one bundle resume each
    // other, which is what a deployment owner re-running after a lost connection
    // wants; two different `--name`s over one bundle are two imports, which
    // is what somebody loading the same bundle into a second space wants.
    let name = flags
        .named
        .get("--name")
        .cloned()
        .unwrap_or_else(|| bundle.clone());

    let body = json!({
        "$space": space,
        "bundle": bundle,
        "name": name,
    });

    let op_path = format!("/op/{}", ordo_host::exit_ops::IMPORT);
    // **No `Idempotency-Key`, and the import's name is why.** The op does not
    // require one (`platform_ops`'s spec says so and gives the argument): the
    // batch leases in `$replay` are keyed by this import's name and
    // fingerprinted by their source ids, so a re-run under the same name
    // resumes. It does NOT refuse a changed bundle whose ids are unchanged:
    // the fingerprint covers source ids only (security-review-6.md S6-006). A header would
    // add a second, weaker answer to a question the parameter already settles.
    // Re-running is the right move and is safe, which is the opposite of
    // `space create`'s advice and for the opposite reason: the name makes
    // the retry a resume rather than a second act.
    let value = match post_touching(
        &host,
        &op_path,
        flags,
        &token,
        &space,
        &body,
        None,
        "re-run with the same --name to resume whatever landed; it will not import twice",
    )
    .await
    {
        Ok(v) => v,
        Err(o) => return o,
    };

    let row = match value["rows"].as_array().and_then(|r| r.first()) {
        Some(row) => row,
        None => {
            return Outcome::failed(format!(
                "REFUSED  the deployment answered with no result row: {value}\n"
            ))
        }
    };
    render_imported(row)
}

/// What an import did, as a deployment owner reads it.
///
/// **The skipped counts are printed even when they are zero.** A resume is
/// the case this command exists to make safe, and a deployment owner who cannot see
/// that a run skipped 900 batches cannot tell a resume from a fresh import
/// that found nothing to do.
fn render_imported(row: &Value) -> Outcome {
    let n = |k: &str| row[k].as_u64().unwrap_or(0);
    let mut out = format!(
        "IMPORTED {} rows into {}\n",
        n("rows"),
        row["space"].as_str().unwrap_or("?"),
    );
    out.push_str(&format!(
        "         bundle {}  as `{}`\n",
        row["bundle"].as_str().unwrap_or("?"),
        row["name"].as_str().unwrap_or("?"),
    ));
    if let Some(entities) = row["entities"].as_array() {
        for e in entities {
            out.push_str(&format!(
                "           {:<24} {} rows\n",
                e["entity"].as_str().unwrap_or("?"),
                e["rows"].as_u64().unwrap_or(0),
            ));
        }
    }
    out.push_str(&format!(
        "         {} command groups · {} batches written, {} already there\n",
        n("groups"),
        n("batchesWritten"),
        n("batchesSkipped"),
    ));
    out.push_str(&format!(
        "         {} people mapped from the staged `.people` file\n",
        n("peopleMapped"),
    ));
    out.push_str(&format!(
        "         {} objects attached, {} already there\n",
        n("objectsAttached"),
        n("objectsSkipped"),
    ));
    Outcome::ok(out)
}

/// The host, the token and the space a secret command talks to the door
/// with, or the refusal that says which is missing.
async fn secret_door(flags: &Flags) -> Result<(Host, String, String), Outcome> {
    owner_door(flags, "ordo secret").await
}

/// [`secret_door`] for any owner command, named in the refusal.
async fn owner_door(flags: &Flags, cmd: &str) -> Result<(Host, String, String), Outcome> {
    let host = match requested(flags) {
        Some(Ok(h)) => h,
        Some(Err(e)) => return Err(Outcome::usage(e)),
        None => {
            return Err(Outcome::usage(format!(
                "`{cmd}` talks to the deployment's door: `--host <h>` or {HOST_ENV} is \
                 required\n"
            )))
        }
    };
    let token = token(flags).await.map_err(Outcome::usage)?;
    let space = space(flags).map_err(Outcome::usage)?;
    Ok((host, token, space))
}

/// The hosts a listed secret is bound to, in words.
fn bound_words(row: &Value) -> String {
    let hosts: Vec<&str> = row["hosts"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if hosts.is_empty() {
        "bound to no host: the program declares no `secret` by this name".into()
    } else {
        format!("bound to {}", hosts.join(", "))
    }
}

/// `ordo secret set <name>`: seal `value` as the secret's next version
/// (`std.deployment.setSecret`). The value came from standard input; one
/// trailing line end is dropped, as a file form drops it.
pub async fn set_secret_over_the_wire(flags: &Flags, name: &str, mut value: Vec<u8>) -> Outcome {
    if value.ends_with(b"\n") {
        value.pop();
        if value.ends_with(b"\r") {
            value.pop();
        }
    }
    if value.is_empty() {
        return Outcome::usage(
            "standard input held no value; pipe one in: `ordo secret set <name> < key.txt`\n"
                .into(),
        );
    }
    let Ok(text) = String::from_utf8(value) else {
        return Outcome::usage("a secret's value is UTF-8 text; standard input was not\n".into());
    };
    let (host, token, space) = match secret_door(flags).await {
        Ok(d) => d,
        Err(o) => return o,
    };
    let op_path = format!("/op/{}", ordo_host::secrets::SET);
    let body = json!({"$space": space, "name": name, "value": text});
    drop(text);
    let value = match post_touching(&host, &op_path, flags, &token, &space, &body, None, "").await {
        Ok(v) => v,
        Err(o) => return o,
    };
    let row = &value["rows"][0];
    Outcome::ok(format!(
        "SET      secret {} version {}; {}\n",
        row["name"].as_str().unwrap_or(name),
        row["version"].as_u64().unwrap_or(0),
        bound_words(row)
    ))
}

/// `ordo secret ls`: every secret with a value, its bound hosts, version,
/// and who set it when (`std.deployment.secrets`). Never a value.
pub async fn list_secrets_over_the_wire(flags: &Flags) -> Outcome {
    let (host, token, space) = match secret_door(flags).await {
        Ok(d) => d,
        Err(o) => return o,
    };
    let op_path = format!("/op/{}", ordo_host::secrets::LIST);
    let value = match get_json_in(&host, flags, &op_path, &token, &space).await {
        Ok(v) => v,
        Err(o) => return o,
    };
    let rows = value["rows"].as_array().cloned().unwrap_or_default();
    if rows.is_empty() {
        return Outcome::ok(
            "no secrets are set; `ordo secret set <name> < key.txt` sets one\n".into(),
        );
    }
    let mut out = String::new();
    for row in &rows {
        out.push_str(&format!(
            "{}  version {}  set by {} at {}  {}\n",
            row["name"].as_str().unwrap_or("?"),
            row["version"].as_u64().unwrap_or(0),
            row["setBy"].as_str().unwrap_or("?"),
            row["setAt"].as_u64().unwrap_or(0),
            bound_words(row)
        ));
    }
    Outcome::ok(out)
}

/// `ordo secret rm <name>`: remove the secret's value
/// (`std.deployment.removeSecret`). A function that uses it is then refused
/// with `secret_not_set` until it is set again.
pub async fn remove_secret_over_the_wire(flags: &Flags, name: &str) -> Outcome {
    let (host, token, space) = match secret_door(flags).await {
        Ok(d) => d,
        Err(o) => return o,
    };
    let op_path = format!("/op/{}", ordo_host::secrets::REMOVE);
    let body = json!({"$space": space, "name": name});
    let value = match post_touching(&host, &op_path, flags, &token, &space, &body, None, "").await {
        Ok(v) => v,
        Err(o) => return o,
    };
    let row = &value["rows"][0];
    Outcome::ok(format!(
        "REMOVED  secret {} (it was version {})\n",
        row["name"].as_str().unwrap_or(name),
        row["version"].as_u64().unwrap_or(0)
    ))
}

/// `ordo fn runs [<name>] [--limit N]`: function runs, newest first
/// (`std.deployment.functionRuns`). Never a log line; `ordo fn log` shows one.
pub async fn list_fn_runs_over_the_wire(
    flags: &Flags,
    function: Option<&str>,
    limit: Option<u64>,
) -> Outcome {
    let (host, token, space) = match owner_door(flags, "ordo fn").await {
        Ok(d) => d,
        Err(o) => return o,
    };
    let mut query = Vec::new();
    if let Some(f) = function {
        query.push(format!("function={}", query_escape(f)));
    }
    if let Some(n) = limit {
        query.push(format!("limit={n}"));
    }
    let mut op_path = format!("/op/{}", ordo_host::fn_runs::RUNS);
    if !query.is_empty() {
        op_path = format!("{op_path}?{}", query.join("&"));
    }
    let value = match get_json_in(&host, flags, &op_path, &token, &space).await {
        Ok(v) => v,
        Err(o) => return o,
    };
    let rows = value["rows"].as_array().cloned().unwrap_or_default();
    if rows.is_empty() {
        return Outcome::ok(match function {
            Some(f) => format!("no runs of `{f}` are kept\n"),
            None => "no function runs are kept\n".into(),
        });
    }
    let mut out = String::from("RUN  WHEN  FUNCTION  VERSION  TENANT  OUTCOME  MS  LOG  WHO\n");
    for row in &rows {
        out.push_str(&format!(
            "{}  {}  {}  {}  {}  {}  {}  {}  {}\n",
            row["seq"].as_u64().unwrap_or(0),
            crate::signin::utc(row["startedAt"].as_u64().unwrap_or(0)),
            row["function"].as_str().unwrap_or("?"),
            short_version(row["version"].as_str().unwrap_or("?")),
            row["tenant"].as_str().unwrap_or("?"),
            row["outcome"].as_str().unwrap_or("?"),
            row["wallMs"].as_u64().unwrap_or(0),
            row["logLines"].as_u64().unwrap_or(0),
            row["principal"].as_str().unwrap_or("?"),
        ));
    }
    Outcome::ok(out)
}

/// The outbound calls a run had refused for where they went, one line per
/// host and reason, beside its outbound calls (owner, 2026-12-24):
/// `blocked  elsewhere.com host_not_allowed x3, first 2026-12-24 10:00:01
/// UTC, last ...`. Nothing when there were none.
fn blocked_lines(r: &Value) -> String {
    let list = r["blocked"].as_array().cloned().unwrap_or_default();
    let more = r["blockedMore"].as_u64().unwrap_or(0);
    if list.is_empty() && more == 0 {
        return String::new();
    }
    let mut out = String::new();
    for (i, b) in list.iter().enumerate() {
        let ms = |k: &str| b[k].as_u64().unwrap_or(0) / 1000;
        let count = b["count"].as_u64().unwrap_or(1);
        let when = if count > 1 {
            format!(
                ", first {}, last {}",
                crate::signin::utc(ms("firstMs")),
                crate::signin::utc(ms("lastMs"))
            )
        } else {
            format!(", at {}", crate::signin::utc(ms("firstMs")))
        };
        out.push_str(&format!(
            "{}{} {} x{count}{when}\n",
            if i == 0 { "blocked  " } else { "         " },
            b["host"].as_str().unwrap_or(""),
            b["reason"].as_str().unwrap_or(""),
        ));
    }
    if more > 0 {
        out.push_str(&format!(
            "{}and {more} more attempts at other hosts\n",
            if list.is_empty() {
                "blocked  "
            } else {
                "         "
            }
        ));
    }
    out
}

/// `ordo fn log <seq>`: one run, its measures and the lines it logged
/// (`std.deployment.functionRun`).
pub async fn show_fn_run_over_the_wire(flags: &Flags, seq: u64) -> Outcome {
    let (host, token, space) = match owner_door(flags, "ordo fn").await {
        Ok(d) => d,
        Err(o) => return o,
    };
    let op_path = format!("/op/{}?seq={seq}", ordo_host::fn_runs::RUN);
    let value = match get_json_in(&host, flags, &op_path, &token, &space).await {
        Ok(v) => v,
        Err(o) => return o,
    };
    let r = &value["rows"][0];
    let n = |k: &str| r[k].as_u64().unwrap_or(0);
    let t = |k: &str| r[k].as_str().unwrap_or("").to_string();
    let hosts: Vec<&str> = r["hosts"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut out = format!(
        "run {}  {}@{}  in {}\n\
         when     {}\n\
         who      {}\n\
         outcome  {}{}\n\
         took     {} ms wall, {} ms CPU, {} bytes peak memory\n\
         fetches  {} ({} bytes out, {} in){}\n",
        n("seq"),
        t("function"),
        short_version(&t("version")),
        t("tenant"),
        crate::signin::utc(n("startedAt")),
        t("principal"),
        t("outcome"),
        match t("message") {
            m if m.is_empty() => String::new(),
            m => format!(": {m}"),
        },
        n("wallMs"),
        n("cpuMs"),
        n("peakMemory"),
        n("fetches"),
        n("bytesOut"),
        n("bytesIn"),
        if hosts.is_empty() {
            String::new()
        } else {
            format!(" to {}", hosts.join(", "))
        },
    );
    out.push_str(&blocked_lines(r));
    let logs = r["logs"].as_array().cloned().unwrap_or_default();
    if logs.is_empty() {
        out.push_str("log      nothing logged\n");
    } else {
        out.push_str("log\n");
        for l in &logs {
            out.push_str(&format!(
                "  {:<5}  {}\n",
                l["level"].as_str().unwrap_or("info"),
                l["text"].as_str().unwrap_or("")
            ));
        }
    }
    Outcome::ok(out)
}

/// `ordo versions label --host`: set or clear a stored version's label
/// through `std.deployment.label`, deployment owner only. Prints what the
/// direct path prints.
pub async fn label_over_the_wire(
    host: &Host,
    flags: &Flags,
    version: &str,
    label: Option<&str>,
) -> Outcome {
    let token = match token(flags).await {
        Ok(t) => t,
        Err(e) => return Outcome::usage(e),
    };
    let space = match space(flags) {
        Ok(s) => s,
        Err(e) => return Outcome::usage(e),
    };
    let op_path = format!("/op/{}", ordo_host::deploy_ops::LABEL);
    let mut body = json!({ "$space": space, "version": version });
    if let Some(l) = label {
        body["label"] = Value::String(l.to_string());
    }
    let value = match post_touching(host, &op_path, flags, &token, &space, &body, None, "").await {
        Ok(v) => v,
        Err(o) => return o,
    };
    let row = &value["rows"][0];
    Outcome::ok(crate::deployment::labelled(
        row["ordinal"].as_u64(),
        row["version"].as_str().unwrap_or(version),
        row["label"].as_str(),
    ))
}

/// `ordo versions diff --host`: two stored versions compared by the
/// deployment (`std.deployment.diff`), rendered as the direct path renders
/// them.
pub async fn diff_over_the_wire(
    host: &Host,
    flags: &Flags,
    a: &str,
    b: &str,
    schema: bool,
    source: bool,
) -> Outcome {
    let token = match token(flags).await {
        Ok(t) => t,
        Err(e) => return Outcome::usage(e),
    };
    let space = match space(flags) {
        Ok(s) => s,
        Err(e) => return Outcome::usage(e),
    };
    let op_path = format!(
        "/op/{}?a={}&b={}&schema={schema}&source={source}",
        ordo_host::deploy_ops::DIFF,
        query_escape(a),
        query_escape(b),
    );
    let value = match get_json_in(host, flags, &op_path, &token, &space).await {
        Ok(v) => v,
        Err(o) => return o,
    };
    match ordo_host::versions_diff::VersionDiff::from_json(&value["rows"][0]) {
        Ok(d) => Outcome::ok(d.render()),
        Err(e) => Outcome::failed(format!("REFUSED  {e}\n")),
    }
}

/// One deploy op's result row through the door: a `POST` with a touch for
/// a change, a `GET` for a read. A refusal is the door's, rendered as every
/// `--host` command renders one.
pub(crate) async fn door_op(
    host: &Host,
    flags: &Flags,
    op: &str,
    params: Value,
    write: bool,
) -> Result<Value, Outcome> {
    let space = space(flags).map_err(Outcome::usage)?;
    door_op_in(host, flags, &space, op, params, write).await
}

/// [`door_op`] for a command whose own `--space` names something else (a
/// quota's tenant): the deployment's space is given by the caller.
pub(crate) async fn door_op_in(
    host: &Host,
    flags: &Flags,
    space: &str,
    op: &str,
    params: Value,
    write: bool,
) -> Result<Value, Outcome> {
    let rows = door_rows_in(host, flags, space, op, params, write).await?;
    Ok(rows.first().cloned().unwrap_or(Value::Null))
}

/// Every result row of a deploy op, for the ops that answer a list.
pub(crate) async fn door_rows_in(
    host: &Host,
    flags: &Flags,
    space: &str,
    op: &str,
    params: Value,
    write: bool,
) -> Result<Vec<Value>, Outcome> {
    let token = token(flags).await.map_err(Outcome::usage)?;
    let space = space.to_string();
    let value = if write {
        let path = format!("/op/{op}");
        let mut body = params;
        body["$space"] = Value::String(space.clone());
        post_touching(host, &path, flags, &token, &space, &body, None, "").await?
    } else {
        let path = ordo_door_client::op_path(op, &params);
        get_json_in(host, flags, &path, &token, &space).await?
    };
    Ok(value["rows"].as_array().cloned().unwrap_or_default())
}

/// `ordo plan --host`: what applying the program would do, worked out by
/// the deployment (`std.deployment.plan`) and rendered. Exit 1 when the
/// apply would refuse or any change is refused, so a script cannot gate a
/// deploy on a report it did not read.
pub async fn plan_over_the_wire(host: &Host, flags: &Flags, source: &str, path: &str) -> Outcome {
    let row = match door_op(
        host,
        flags,
        ordo_host::deploy_ops::PLAN,
        json!({ "program": source }),
        true,
    )
    .await
    {
        Ok(r) => r,
        Err(o) => return o,
    };
    let mut out = format!(
        "program    {path}\nversion    {}\nserving    {}\n",
        row["version"].as_str().unwrap_or("?"),
        row["serving"].as_str().unwrap_or("nothing"),
    );
    if row["alreadyStored"].as_bool() == Some(true) {
        out.push_str("stored     this exact version is already stored\n");
    }
    for n in row["notes"].as_array().into_iter().flatten() {
        out.push_str(&format!("note       {}\n", n.as_str().unwrap_or("")));
    }
    let would = &row["would"];
    let mut refused = false;
    let verdict = match would["state"].as_str() {
        Some("create") => format!(
            "create     an empty database: {} entities would be created",
            would["entities"].as_u64().unwrap_or(0)
        ),
        Some("matches") => format!(
            "matches    the database already holds the schema ({} pending)",
            would["pending"].as_u64().unwrap_or(0)
        ),
        Some("migrate") => "migrate    the apply would make the safe changes itself".to_string(),
        Some("held") => {
            format!(
            "held       the apply would store the program and not activate it: the changes need \
             a stored plan, `ordo evolve --from <serving> --to <version> --run` after `ordo \
             apply --no-activate`, or set {}",
            row["safeChangesSetting"].as_str().unwrap_or("the safe-change setting")
        )
        }
        Some("refused") => {
            refused = true;
            format!(
                "REFUSED    {}",
                would["message"]
                    .as_str()
                    .unwrap_or("the apply would refuse")
            )
        }
        _ => "?".to_string(),
    };
    out.push_str(&format!("\nWOULD\n  {verdict}\n"));
    let changes = row["changes"].as_array().cloned().unwrap_or_default();
    let mut frozen = false;
    out.push_str(&format!("\nCHANGES ({})\n", changes.len()));
    for c in &changes {
        out.push_str(&format!(
            "  {}  {}  {}\n",
            c["class"].as_str().unwrap_or("?"),
            c["code"].as_str().unwrap_or("?"),
            c["change"].as_str().unwrap_or("?"),
        ));
        for r in c["refused"].as_array().into_iter().flatten() {
            refused = true;
            out.push_str(&format!("      REFUSED  {}\n", r.as_str().unwrap_or("?")));
        }
        if !c["freeze"].is_null() {
            frozen = true;
            out.push_str(&format!("      freeze   {}\n", freeze_text(&c["freeze"])));
        }
    }
    if frozen {
        out.push_str(&format!("  {FREEZE_NOTE}\n"));
    }
    out.push_str(&ops_section(&row["ops"]));
    if refused {
        Outcome::failed(out)
    } else {
        Outcome::ok(out)
    }
}

/// One freeze estimate, as `ordo plan` and `ordo evolve` print it.
pub(crate) fn freeze_text(freeze: &Value) -> String {
    format!(
        "{} over {} space(s), {} row(s)",
        freeze["estimate"].as_str().unwrap_or("unknown"),
        freeze["spaces"].as_i64().unwrap_or(0),
        freeze["rows"].as_i64().unwrap_or(0),
    )
}

/// What a printed freeze estimate is worth.
pub(crate) const FREEZE_NOTE: &str =
    "freeze is estimated from a read-only scan, so it is a floor. \
     A tenant moved with dual writes keeps writing.";

/// The plan's OPS section: each op and routine the program removes, adds
/// or renames, and the live guest shares naming a removed op. Never a
/// refusal. Empty when nothing changes.
pub(crate) fn ops_section(ops: &Value) -> String {
    let lines = ordo_host::op_changes::OpChanges::from_json(ops).lines();
    if lines.is_empty() {
        return String::new();
    }
    let n = lines.iter().filter(|l| !l.starts_with(' ')).count();
    let mut out = format!("\nOPS ({n})\n");
    for l in lines {
        out.push_str(&format!("  {l}\n"));
    }
    out
}

/// A program version cut to 12 characters for a table.
fn short_version(v: &str) -> &str {
    &v[..v.char_indices().nth(12).map_or(v.len(), |(i, _)| i)]
}

use ordo_door_client::encode as query_escape;

#[cfg(test)]
mod tests {
    use super::*;

    /// `ordo fn log` shows blocked hosts and the reason word beside the
    /// outbound calls (owner, 2026-12-24).
    #[test]
    fn a_runs_blocked_calls_are_one_line_each() {
        let r = json!({
            "blocked": [
                {"host": "elsewhere.com", "reason": "host_not_allowed", "count": 3,
                 "firstMs": 1_000_000, "lastMs": 1_002_000},
                {"host": "inside.example:8443", "reason": "host_denied", "count": 1,
                 "firstMs": 1_000_000, "lastMs": 1_000_000},
            ],
            "blockedMore": 2,
        });
        let text = blocked_lines(&r);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(lines[0].starts_with("blocked  elsewhere.com host_not_allowed x3, first "));
        assert!(lines[1].contains("inside.example:8443 host_denied x1, at "));
        assert!(lines[2].contains("and 2 more"));
        assert_eq!(blocked_lines(&json!({"blocked": []})), "");
    }

    #[test]
    fn every_door_class_given_a_hint_is_in_the_wire_inventory() {
        const DOC: &str = include_str!("../../../docs/api-engine-design.md");
        for (code, _) in DOOR_HINTS {
            assert!(
                DOC.lines()
                    .any(|l| l.trim().starts_with(&format!("| `{code}` |"))),
                "`{code}` has a hint here and is in no wire inventory"
            );
        }
        let out = door_failure(&DoorError::Refused {
            status: 403,
            code: "presence_required".into(),
            message: "m".into(),
            setting: None,
            retry: None,
        });
        assert!(out.report.contains("ordo login --touch"), "{}", out.report);
    }

    #[test]
    fn a_bare_host_gets_https_and_a_spelled_scheme_is_kept() {
        let parts = |s: &str| {
            let u = Host::parse(s).unwrap().url;
            (u.host, u.port, u.https)
        };
        assert_eq!(
            parts("deploy.example.com"),
            ("deploy.example.com".into(), 443, true)
        );
        // The local `ordo dev` case: plaintext, spelled, and not upgraded.
        assert_eq!(
            parts("http://127.0.0.1:4000"),
            ("127.0.0.1".into(), 4000, false)
        );
        assert_eq!(
            parts("https://ordo.example.com:8443"),
            ("ordo.example.com".into(), 8443, true)
        );
        // A bare host with a port is still https.
        assert!(parts("ordo.example.com:8443").2);
    }

    #[test]
    fn a_door_call_has_no_limit_unless_one_is_set() {
        assert_eq!(door_timeout_from(None, None), Ok(None));
        assert_eq!(door_timeout_from(None, Some("  ".into())), Ok(None));
        assert_eq!(Host::parse("deploy.example.com").unwrap().timeout, None);
        assert_eq!(
            door_timeout_from(None, Some("90".into())),
            Ok(Some(Duration::from_secs(90)))
        );
        // The flag wins over the environment.
        assert_eq!(
            door_timeout_from(Some("5"), Some("90".into())),
            Ok(Some(Duration::from_secs(5)))
        );
        // Every command that takes `--host` takes the bound.
        let mut flags = crate::deployment::Flags::default();
        flags
            .named
            .insert("--host".into(), "http://127.0.0.1:4000".into());
        flags.named.insert(DOOR_TIMEOUT_FLAG.into(), "7".into());
        assert_eq!(flags.only(&["--host"]), Ok(()));
        assert!(flags.only(&["--db"]).is_err());
        assert_eq!(
            requested(&flags).unwrap().unwrap().timeout,
            Some(Duration::from_secs(7))
        );
        for bad in ["0", "ten", "-1"] {
            let e = door_timeout_from(Some(bad), None).unwrap_err();
            assert!(
                e.contains(DOOR_TIMEOUT_FLAG) && e.contains(DOOR_TIMEOUT_ENV),
                "{e}"
            );
        }
    }

    #[test]
    fn the_door_answer_size_defaults_to_4_mib_and_refuses_outside_its_range() {
        assert_eq!(door_max_answer_from(None, None), Ok(4 * 1024 * 1024));
        assert_eq!(
            door_max_answer_from(None, Some(" ".into())),
            Ok(4 * 1024 * 1024)
        );
        assert_eq!(door_max_answer_from(None, Some("65536".into())), Ok(65536));
        // The flag wins over the environment.
        assert_eq!(
            door_max_answer_from(Some("131072"), Some("65536".into())),
            Ok(131072)
        );
        assert_eq!(
            door_max_answer_from(None, Some("1073741824".into())),
            Ok(1 << 30)
        );
        for bad in ["65535", "1073741825", "0", "big"] {
            let e = door_max_answer_from(None, Some(bad.into())).unwrap_err();
            assert!(
                e.contains(DOOR_MAX_ANSWER_ENV)
                    && e.contains(&format!("`{bad}`"))
                    && e.contains("from 65536 to 1073741824")
                    && e.contains(DOOR_MAX_ANSWER_FLAG),
                "{e}"
            );
        }
        let e = door_max_answer_from(Some("1"), None).unwrap_err();
        assert!(e.starts_with(DOOR_MAX_ANSWER_FLAG), "{e}");
        // Every command that takes `--host` takes it.
        let mut flags = crate::deployment::Flags::default();
        flags
            .named
            .insert("--host".into(), "http://127.0.0.1:4000".into());
        flags
            .named
            .insert(DOOR_MAX_ANSWER_FLAG.into(), "70000".into());
        assert_eq!(flags.only(&["--host"]), Ok(()));
        assert_eq!(requested(&flags).unwrap().unwrap().max_answer, 70000);
    }

    #[test]
    fn a_host_command_takes_the_identity_flags_for_its_sign_in() {
        let mut flags = crate::deployment::Flags::default();
        flags
            .named
            .insert("--host".into(), "http://127.0.0.1:4000".into());
        flags
            .named
            .insert(crate::signin::IDENTITY_TIMEOUT_FLAG.into(), "9".into());
        flags.named.insert(
            crate::signin::IDENTITY_MAX_ANSWER_FLAG.into(),
            "8192".into(),
        );
        assert_eq!(flags.only(&["--host"]), Ok(()));
        let ctx = flags.sign_in_ctx();
        assert_eq!(ctx.limit_flags.timeout.as_deref(), Some("9"));
        assert_eq!(ctx.limit_flags.max_answer.as_deref(), Some("8192"));
        let l = crate::signin::identity_limits(&ctx).unwrap();
        assert_eq!(l.timeout, Duration::from_secs(9));
        assert_eq!(l.max_answer, 8192);
        // A command with no door does not take them.
        assert!(flags.only(&["--db"]).is_err());
    }

    #[test]
    fn an_answer_too_large_names_the_flag_and_the_environment() {
        let out = door_failure(&DoorError::TooLarge {
            url: "https://h/op/x".into(),
            max: 4194304,
            setting: None,
        });
        assert!(
            out.report.contains(DOOR_MAX_ANSWER_FLAG)
                && out.report.contains(DOOR_MAX_ANSWER_ENV)
                && out.report.contains("now 4194304 bytes"),
            "{}",
            out.report
        );
    }

    #[tokio::test]
    async fn a_set_limit_ends_a_silent_call_and_names_the_setting() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Accepts and never answers.
        let held = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(socket);
        });
        let mut host = Host::parse(&format!("http://{addr}")).unwrap();
        host.timeout = Some(Duration::from_secs(1));
        let asked = host.request(DoorRequest::get("/health/deep"));
        let e = host.client().send(asked).await.unwrap_err();
        assert!(matches!(e, DoorError::TimedOut { secs: 1, .. }), "{e}");
        let out = door_failure(&e);
        assert!(
            out.report.contains(DOOR_TIMEOUT_FLAG) && out.report.contains(DOOR_TIMEOUT_ENV),
            "{}",
            out.report
        );
        held.abort();
    }

    #[test]
    fn a_failure_the_door_did_not_answer_says_what_happened() {
        let out = door_failure(&DoorError::TimedOut {
            url: "https://h/op/x".into(),
            secs: 5,
            setting: None,
        });
        assert_eq!(
            out.report,
            "REFUSED  the deployment at https://h/op/x did not answer within 5 seconds; wait \
             longer with --door-timeout-secs <n> or ORDO_DOOR_TIMEOUT_SECS, or unset both for \
             no limit\n"
        );
        let out = door_failure(&DoorError::Failed {
            status: 502,
            code: String::new(),
            message: "bad gateway".into(),
            setting: None,
            retry: None,
        });
        assert_eq!(out.report, "REFUSED  502: bad gateway\n");
    }

    #[test]
    fn a_host_with_a_path_is_refused_rather_than_truncated() {
        // The op path is the client's, so a host that carries one is a
        // mistake rather than a prefix to honour.
        assert!(Host::parse("https://ordo.example.com/api").is_err());
        assert!(Host::parse("https://").is_err());
        assert!(Host::parse("https://h:not-a-port").is_err());
    }

    #[test]
    fn an_empty_host_selects_the_local_dev_address() {
        let mut flags = crate::deployment::Flags::default();
        flags.named.insert("--host".into(), "".into());
        let host = requested(&flags).unwrap().unwrap();
        assert_eq!(host.url("/op/x"), "http://127.0.0.1:4000/op/x");
    }

    #[test]
    fn the_url_round_trips_the_scheme_and_omits_a_default_port() {
        assert_eq!(
            Host::parse("deploy.example.com").unwrap().url("/op/x"),
            "https://deploy.example.com/op/x"
        );
        assert_eq!(
            Host::parse("http://127.0.0.1:4000").unwrap().url("/op/x"),
            "http://127.0.0.1:4000/op/x"
        );
    }
}
