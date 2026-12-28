//! `ordo usage`.

use super::door::door_only;
use super::flags::Flags;
use super::outcome::Outcome;
use super::quota::parse_u64;
use ordo_door_client::encode;

// ── usage ────────────────────────────────────────────────────────────────

/// The one-line description every `ordo usage` usage error repeats — the
/// CLI's own words for M3's boundary (`plan-production-ops.md` "the
/// billing boundary"): the platform emits records, and building an invoice
/// on top of them is somebody else's job.
const USAGE_TEXT: &str = "ordo usage --space <s> --from <secs> --to <secs> --host <h>\n\
     Ordo meters. It does not invoice.\n";

/// `ordo usage --space <s> --from <secs> --to <secs>` — 17n M3: the records
/// `GET /usage` answers, one a line, gaps (18d R-O5) included. `--space`
/// names the tenant; the route checks the caller in the deployment's own
/// space without being told which that is.
pub(super) async fn usage(flags: Flags) -> Outcome {
    if let Err(e) = flags.only(&["--space", "--from", "--to", "--host", "--token"]) {
        return Outcome::usage(e);
    }
    let (Ok(space), Ok(from), Ok(to)) = (
        flags.require("--space"),
        parse_u64(&flags, "--from"),
        parse_u64(&flags, "--to"),
    ) else {
        return Outcome::usage(USAGE_TEXT.into());
    };
    let host = match door_only(&flags) {
        Ok(h) => h,
        Err(o) => return o,
    };
    let path = format!("/usage?space={}&from={from}&to={to}", encode(space));
    match crate::wire::get_lines(&host, &flags, &path).await {
        Ok(records) => Outcome::ok(records.iter().map(|r| format!("{r}\n")).collect()),
        Err(o) => o,
    }
}
