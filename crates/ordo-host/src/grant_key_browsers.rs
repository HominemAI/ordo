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
//! mistake. A program may send either header or neither, so it is no proof
//! of who calls.

use std::sync::Arc;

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
    router.layer(axum::middleware::from_fn_with_state(access, refuse))
}

fn from_a_browser(headers: &HeaderMap) -> bool {
    headers.contains_key("origin") || headers.contains_key("sec-fetch-site")
}

async fn refuse(
    State(access): State<Arc<SwappableAccess>>,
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
    eprintln!("door: an API key sent from a browser was refused; {FROM_BROWSERS_ENV}=on admits it");
    ApiError::new(
        ErrorCode::AccessDenied,
        format!(
            "this API key was sent from a browser, where every visitor can read it. Fix: call \
             from a server; or the deployment owner sets {FROM_BROWSERS_ENV}=on"
        ),
    )
    .into_response()
}
