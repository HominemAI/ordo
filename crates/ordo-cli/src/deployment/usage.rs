//! `ordo usage`.

use super::connect::connect;
use super::flags::Flags;
use super::outcome::Outcome;
use super::quota::parse_u64;

// ── usage ────────────────────────────────────────────────────────────────

/// The one-line description every `ordo usage` usage error repeats — the
/// CLI's own words for M3's boundary (`plan-production-ops.md` "the
/// billing boundary"): the platform emits records, and building an invoice
/// on top of them is somebody else's job.
const USAGE_TEXT: &str = "ordo usage --space <s> --from <secs> --to <secs> [--db <name>]\n\
     Ordo meters. It does not invoice.\n";

/// `ordo usage --space <s> --from <secs> --to <secs>` — 17n M3, the CLI
/// twin of `GET /usage`. Both render through `ordo_exec::usage::
/// render_between`, so the two surfaces say byte-identical things about
/// the same closed period, gaps (18d R-O5) included.
pub(super) async fn usage(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&["--space", "--from", "--to", "--db"]) {
        return Outcome::usage(e);
    }
    let space = match flags.require("--space") {
        Ok(s) => s.to_string(),
        Err(_) => return Outcome::usage(USAGE_TEXT.into()),
    };
    let from = match parse_u64(&flags, "--from") {
        Ok(n) => n,
        Err(_) => return Outcome::usage(USAGE_TEXT.into()),
    };
    let to = match parse_u64(&flags, "--to") {
        Ok(n) => n,
        Err(_) => return Outcome::usage(USAGE_TEXT.into()),
    };
    let pool = match connect(&flags).await {
        Ok(p) => p,
        Err(o) => return o,
    };
    match ordo_exec::usage::render_between(&pool, &space, from, to).await {
        Ok(out) => Outcome::ok(out),
        Err(e) => Outcome::failed(format!("database: {e}\n")),
    }
}
