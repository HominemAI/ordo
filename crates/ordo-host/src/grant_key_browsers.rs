//! An API key sent from a browser, refused by default (owner, 2026-12-27;
//! `design-public-path.md` §7).
//!
//! Every visitor of a page can read a key the page holds. So a request that
//! carries a held API key and a browser's headers is refused on every route,
//! before the door reads anything else, unless
//! `ORDO_GRANT_KEYS_FROM_BROWSERS=on`.
//!
//! A browser is known by `Origin` or `Sec-Fetch-Site`, which it writes
//! itself and a page cannot remove. This stops a key being put in a page by
//! mistake. It is advisory: a program may send either header or neither, so
//! it is no proof of who calls.
//!
//! Every refusal is recorded on the security stream, where repeats collapse.
//! The service log says it once per quiet gap (`ORDO_SECLOG_COLLAPSE_SECS`),
//! with how many it left out.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Router;
use ordo_api::router::bearer;
use ordo_api::{AccessChecker, ApiError, DoorRefusal, ErrorCode};

use crate::grant_keys::{is_key_shape, FROM_BROWSERS_ENV};
use crate::peer_door::PEER_GATE_OP;
use crate::runtime::SwappableAccess;

/// Refuse a browser's API key in front of `router`.
pub fn apply(router: Router, access: Arc<SwappableAccess>) -> Router {
    let state = Refuser {
        access,
        said: Arc::default(),
    };
    router.layer(axum::middleware::from_fn_with_state(state, refuse))
}

#[derive(Clone)]
struct Refuser {
    access: Arc<SwappableAccess>,
    said: Arc<Mutex<Said>>,
}

/// When the log last said it, and how often it kept quiet since.
#[derive(Default)]
struct Said {
    at: Option<Instant>,
    kept_quiet: u64,
}

impl Said {
    /// Is it said at `now`? With how many were left out since the last.
    fn again(&mut self, now: Instant, gap: Duration) -> Option<u64> {
        if self
            .at
            .is_some_and(|at| now.saturating_duration_since(at) < gap)
        {
            self.kept_quiet += 1;
            return None;
        }
        self.at = Some(now);
        Some(std::mem::take(&mut self.kept_quiet))
    }
}

fn from_a_browser(headers: &HeaderMap) -> bool {
    headers.contains_key("origin") || headers.contains_key("sec-fetch-site")
}

async fn refuse(
    State(Refuser { access, said }): State<Refuser>,
    request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let token = bearer(headers).filter(|t| is_key_shape(t) && from_a_browser(headers));
    let refused = token.filter(|t| access.peer().is_some_and(|p| p.refuses_from_browser(t)));
    let Some(token) = refused else {
        return next.run(request).await;
    };
    let path = request.uri().path();
    let op = path
        .strip_prefix("/op/")
        .or_else(|| path.strip_prefix("/fn/"))
        .unwrap_or(PEER_GATE_OP);
    let space = headers.get("x-ordo-space").and_then(|v| v.to_str().ok());
    access.record_refusal(Some(token), space, op, DoorRefusal::KeyFromBrowser);
    let gap = access.peer().map(|p| p.log_gap()).unwrap_or_default();
    let say = said
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .again(Instant::now(), gap);
    if let Some(left_out) = say {
        eprintln!(
            "door: an API key sent from a browser was refused; {FROM_BROWSERS_ENV}=on admits it \
             ({left_out} more refused since this was last said)"
        );
    }
    ApiError::new(
        ErrorCode::AccessDenied,
        format!(
            "this API key was sent from a browser, where every visitor can read it. Fix: call \
             from a server; or the deployment owner sets {FROM_BROWSERS_ENV}=on"
        ),
    )
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeated_refusal_is_said_once_per_quiet_gap_with_the_count_left_out() {
        let gap = Duration::from_secs(60);
        let start = Instant::now();
        let mut said = Said::default();
        assert_eq!(said.again(start, gap), Some(0));
        assert_eq!(said.again(start, gap), None);
        assert_eq!(said.again(start + Duration::from_secs(59), gap), None);
        assert_eq!(said.again(start + gap, gap), Some(2));
        assert_eq!(said.again(start + gap, gap), None);
    }
}
