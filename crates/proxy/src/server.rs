//! The client-facing HTTP surface: one create endpoint, and a model listing.
//!
//! Every refusal has a shape chosen for how clients react to it. A request the
//! allowlist rejects is a 400, which Codex shows and stops on. "Nothing can
//! serve you" is a 429 carrying `usage_limit_reached`, which Codex does not
//! retry. A WebSocket upgrade is 426, which makes Codex fall back to HTTP
//! immediately rather than treating the endpoint as broken.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Extension;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use quotamiser_admission::epoch::{end_of, epoch_of};
use quotamiser_ledger::Refusal;
use quotamiser_protocol::error_body::{openai_error_body, usage_limit_reached_body};
use quotamiser_protocol::request::CreateRequest;
use serde_json::json;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use crate::admission::{Decision, DispatchPreference, Refused};
use crate::dispatch::Head;
use crate::openrouter::model_for;
use crate::openrouter_dispatch::Sent;
use crate::runtime::Runtime;

/// Codex sends its whole conversation every turn, so the cap is generous;
/// it exists to stop an unbounded body, not to shape usage.
pub(crate) const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

const PROVIDER_HEADER: &str = "x-quotamiser-provider";
const MODEL_HEADER: &str = "x-quotamiser-model";
/// `x-quotamiser-dispatch: background` asks for usage recovery on a
/// disconnect; `synchronous` asks for low latency (ADR-0013, ADR-0014).
pub(crate) const DISPATCH_HEADER: &str = "x-quotamiser-dispatch";

/// `x-quotamiser-fallback: none` keeps a request on its own provider: when it
/// is short of capacity the request is refused instead of moving to the
/// OpenRouter route. A voice assistant uses it so it never answers in another
/// model's voice. Without the header the route is used as before.
pub(crate) const FALLBACK_HEADER: &str = "x-quotamiser-fallback";

/// Whether a capacity shortage may move this request to the OpenRouter route.
fn fallback_allowed(headers: &HeaderMap) -> Result<bool, ()> {
    let Some(value) = headers.get(FALLBACK_HEADER) else {
        return Ok(true);
    };
    match value
        .to_str()
        .map(|value| value.trim().to_ascii_lowercase())
    {
        Ok(value) if value == "none" => Ok(false),
        Ok(value) if value == "openrouter" => Ok(true),
        _ => Err(()),
    }
}

fn dispatch_preference(headers: &HeaderMap) -> Result<DispatchPreference, ()> {
    let Some(value) = headers.get(DISPATCH_HEADER) else {
        return Ok(DispatchPreference::Policy);
    };
    match value
        .to_str()
        .map(|value| value.trim().to_ascii_lowercase())
    {
        Ok(value) if value == "synchronous" => Ok(DispatchPreference::Synchronous),
        Ok(value) if value == "background" => Ok(DispatchPreference::Background),
        _ => Err(()),
    }
}

pub fn router(runtime: Arc<Runtime>) -> Router {
    Router::new()
        .route("/v1/responses", post(create_response))
        .route("/v1/models", get(list_models))
        .route("/admin/status", get(admin_status))
        .route("/admin/latches/clear", post(clear_latches))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(runtime)
}

async fn list_models(State(runtime): State<Arc<Runtime>>) -> Response {
    let data: Vec<_> = runtime
        .catalog()
        .keys()
        .map(|id| json!({"id": id, "object": "model", "owned_by": "openai"}))
        .collect();
    axum::Json(json!({"object": "list", "data": data})).into_response()
}

/// Read-only: today's pool counters and the latches that still refuse
/// admission (ADR-0014).
async fn admin_status(State(runtime): State<Arc<Runtime>>) -> Response {
    let pools = runtime.pool_ids();
    let read = runtime
        .ledger()
        .with(move |ledger| {
            let epoch = ledger.current_epoch()?;
            let mut counters = Vec::new();
            for pool in pools {
                if let Some(c) = ledger.counters(&pool, epoch)? {
                    counters.push(json!({
                        "pool_id": pool,
                        "granted": c.granted,
                        "consumed": c.consumed,
                        "reserved": c.reserved,
                        "remaining": c.granted - c.consumed - c.reserved,
                    }));
                }
            }
            let latches: Vec<_> = ledger
                .active_latches()?
                .into_iter()
                .map(|l| {
                    json!({
                        "id": l.id, "scope": l.scope, "reason": l.reason,
                        "evidence": l.evidence, "set_at": l.set_at,
                    })
                })
                .collect();
            Ok(json!({"epoch": epoch, "pools": counters, "latches": latches}))
        })
        .await;
    match read {
        Ok(body) => axum::Json(body).into_response(),
        Err(error) => error_detail(StatusCode::SERVICE_UNAVAILABLE, &error.to_string()),
    }
}

/// Clears latches, either one scope (`{"scope": "openai:small"}`) or all of
/// them (`{"all": true}`). Only from the machine QuotaMiser runs on: the LAN
/// token is shared with clients, so holding it is not enough (ADR-0014).
async fn clear_latches(
    State(runtime): State<Arc<Runtime>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Bytes,
) -> Response {
    if !clear_allowed(peer.map(|Extension(ConnectInfo(addr))| addr)) {
        return error(
            StatusCode::FORBIDDEN,
            "Latches can be cleared only from the machine QuotaMiser runs on.",
        );
    }
    let request: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    let target = match (
        request.get("scope").and_then(serde_json::Value::as_str),
        request.get("all").and_then(serde_json::Value::as_bool),
    ) {
        (Some(scope), None) if !scope.is_empty() => Some(scope.to_owned()),
        (None, Some(true)) => None,
        _ => {
            return error(
                StatusCode::BAD_REQUEST,
                "Send {\"scope\": \"<scope>\"} or {\"all\": true}.",
            );
        }
    };
    let now = runtime.trusted_now().unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64)
    });
    let described = target.clone().unwrap_or_else(|| "all scopes".to_owned());
    let cleared = runtime
        .ledger()
        .with(move |ledger| match &target {
            Some(scope) => ledger.clear_latches(scope, "admin", now),
            None => ledger.clear_all_latches("admin", now),
        })
        .await;
    match cleared {
        Ok(count) => {
            println!("[quotamiser] {count} latch(es) cleared by admin: {described}");
            axum::Json(json!({"cleared": count})).into_response()
        }
        Err(error) => error_detail(StatusCode::SERVICE_UNAVAILABLE, &error.to_string()),
    }
}

/// A listener without connection info is the loopback-only one: the
/// configuration refuses a non-loopback bind without LAN access, and the LAN
/// server always supplies the peer.
fn clear_allowed(peer: Option<SocketAddr>) -> bool {
    peer.is_none_or(|addr| addr.ip().to_canonical().is_loopback())
}

async fn create_response(
    State(runtime): State<Arc<Runtime>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if headers.contains_key(header::UPGRADE) {
        return error(
            StatusCode::UPGRADE_REQUIRED,
            "QuotaMiser serves this endpoint over HTTP only.",
        );
    }

    let Ok(preference) = dispatch_preference(&headers) else {
        return error(
            StatusCode::BAD_REQUEST,
            "x-quotamiser-dispatch accepts only \"synchronous\" or \"background\".",
        );
    };

    let Ok(fallback) = fallback_allowed(&headers) else {
        return error(
            StatusCode::BAD_REQUEST,
            "x-quotamiser-fallback accepts only \"none\" or \"openrouter\".",
        );
    };

    let request = match CreateRequest::parse(&body) {
        Ok(request) => request,
        Err(rejection) => {
            return (StatusCode::BAD_REQUEST, axum::Json(rejection.error_body())).into_response();
        }
    };

    let Some(now) = runtime.trusted_now() else {
        return unavailable_until(
            "QuotaMiser has no trusted reading of the provider's clock, so it cannot tell which day's quota this would spend.",
            None,
        );
    };

    let mut window = match runtime.window().await {
        Ok(window) => window,
        Err(error) => return error_detail(StatusCode::SERVICE_UNAVAILABLE, &error.to_string()),
    };
    // A request arriving between two runs of the clock loop opens the day
    // itself rather than waiting for the loop.
    if let quotamiser_admission::epoch::Window::RolloverDue { epoch } = window {
        if let Err(error) = runtime.ensure_epoch(epoch).await {
            return error_detail(StatusCode::SERVICE_UNAVAILABLE, &error.to_string());
        }
        window = match runtime.window().await {
            Ok(window) => window,
            Err(error) => return error_detail(StatusCode::SERVICE_UNAVAILABLE, &error.to_string()),
        };
    }

    let model = request.model().to_owned();
    let permit = match runtime
        .admitter()
        .admit_with(&request, now, window, preference)
        .await
    {
        Decision::Admitted(permit) => permit,
        Decision::Refused(refused) => {
            // Only a shortage moves on. A request the allowlist or the
            // catalogue rejects would be just as wrong at the next provider.
            if fallback
                && is_capacity_shortage(&refused)
                && let Some(response) = try_openrouter(&runtime, &request, now).await
            {
                return response;
            }
            return refusal_response(refused, now);
        }
    };

    let dispatched = runtime.dispatcher().dispatch(permit).await;
    match dispatched.head {
        Head::Stream {
            status,
            content_type,
            body,
        } => {
            let stream = ReceiverStream::new(body).map(Ok::<Bytes, Infallible>);
            let mut response = Response::builder()
                .status(status)
                .body(Body::from_stream(stream))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                content_type.unwrap_or_else(|| HeaderValue::from_static("text/event-stream")),
            );
            attribute(headers, &model);
            response
        }
        // Upstream refused the request itself; the client sees its answer.
        Head::Refused { status, body, .. } => {
            let mut response = (status, body).into_response();
            attribute(response.headers_mut(), &model);
            response
        }
        Head::RateLimited { retry_after } | Head::CoolingDown { retry_after } => {
            // Nothing was sent and no quota was spent, so the second route may
            // still serve this.
            if fallback && let Some(response) = try_openrouter(&runtime, &request, now).await {
                return response;
            }
            let seconds = retry_after.as_secs().max(1);
            let mut response = unavailable_until(
                "The provider is not accepting requests right now. Nothing was sent, and no quota was spent.",
                Some(now + seconds as i64),
            );
            if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
            response
        }
        Head::NotSent(reason) | Head::OutcomeUnknown(reason) => {
            error_detail(StatusCode::SERVICE_UNAVAILABLE, &reason)
        }
    }
}

/// Whether OpenAI refused for want of capacity, rather than because of
/// something about the request itself.
fn is_capacity_shortage(refused: &Refused) -> bool {
    match refused {
        Refused::Ledger(
            Refusal::InsufficientQuota { .. }
            | Refusal::PoolNotOpen { .. }
            | Refusal::Latched { .. }
            | Refusal::SafetyInputMissing(_)
            | Refusal::SafetyInputExpired(_)
            | Refusal::SafetyBudgetExhausted { .. },
        )
        | Refused::WindowClosed(_) => true,
        Refused::UnknownModel(_)
        | Refused::RolloverDue { .. }
        | Refused::Ledger(Refusal::Untrusted(_))
        | Refused::InputNotCounted(_)
        | Refused::Estimate(_)
        | Refused::LedgerUnavailable(_) => false,
    }
}

/// Tries the second route, if it is configured, open, and known to accept
/// this request's shape. `None` means it could not serve it and the caller's
/// own refusal stands.
async fn try_openrouter(runtime: &Runtime, request: &CreateRequest, now: i64) -> Option<Response> {
    let route = runtime.openrouter()?;
    if !route.is_open() {
        return None;
    }
    // Measured, not advertised: a shape no configured model takes is not sent,
    // because being refused would itself spend one of the day's requests.
    let model = model_for(
        &route.models,
        request.tool_usage(),
        request.needs_structured_output(),
    )?;

    let body = Bytes::from(request.openrouter_body(&model.id));
    match route.dispatcher.send(body, epoch_of(now), now).await {
        Sent::Stream {
            status,
            content_type,
            body,
        } => {
            let stream = ReceiverStream::new(body).map(Ok::<Bytes, Infallible>);
            let mut response = Response::builder()
                .status(status)
                .body(Body::from_stream(stream))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                content_type.unwrap_or_else(|| HeaderValue::from_static("text/event-stream")),
            );
            attribute_to(headers, "openrouter", &model.id);
            Some(response)
        }
        Sent::Refused { status, body } => {
            let mut response = (status, body).into_response();
            attribute_to(response.headers_mut(), "openrouter", &model.id);
            Some(response)
        }
        // Nothing this route can do now; the caller's refusal is the answer.
        Sent::Exhausted { .. } | Sent::HeldBack { .. } => None,
        Sent::Failed(_) => None,
    }
}

fn refusal_response(refused: Refused, now: i64) -> Response {
    let end_of_day = end_of(epoch_of(now));
    match refused {
        Refused::UnknownModel(model) => (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({
                "error": {
                    "message": format!("`{model}` is not a model QuotaMiser is configured to serve."),
                    "type": "invalid_request_error",
                    "param": "model",
                    "code": "model_not_configured",
                }
            })),
        )
            .into_response(),
        Refused::Ledger(Refusal::InsufficientQuota {
            remaining,
            liability,
        }) => unavailable_until(
            &format!(
                "This request could consume up to {liability} tokens and only {remaining} remain in today's free grant. Nothing was sent."
            ),
            Some(end_of_day),
        ),
        Refused::Ledger(Refusal::PoolNotOpen { pool_id, epoch }) => unavailable_until(
            &format!("Pool {pool_id} is not open for epoch {epoch}."),
            Some(end_of_day),
        ),
        Refused::WindowClosed(reason) => unavailable_until(
            &format!(
                "QuotaMiser is not spending quota right now ({reason:?}): the day boundary is too close to tell which day this would be charged to."
            ),
            Some(end_of_day),
        ),
        Refused::RolloverDue { epoch } => unavailable_until(
            &format!("The ledger is still opening epoch {epoch}."),
            None,
        ),
        Refused::Ledger(refusal) => unavailable_until(
            &format!("QuotaMiser is not admitting requests: {refusal:?}. This needs an operator, not a retry."),
            None,
        ),
        Refused::InputNotCounted(detail) => error_detail(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("The input could not be counted, so no upper bound on its cost exists: {detail}"),
        ),
        Refused::Estimate(error) => {
            error_detail(StatusCode::SERVICE_UNAVAILABLE, &error.to_string())
        }
        Refused::LedgerUnavailable(detail) => {
            error_detail(StatusCode::SERVICE_UNAVAILABLE, &detail)
        }
    }
}

fn attribute(headers: &mut HeaderMap, model: &str) {
    attribute_to(headers, "openai", model);
}

/// The client is told which provider and model actually served it, so a drop
/// in quality has somewhere to be traced to.
fn attribute_to(headers: &mut HeaderMap, provider: &'static str, model: &str) {
    headers.insert(PROVIDER_HEADER, HeaderValue::from_static(provider));
    if let Ok(value) = HeaderValue::from_str(model) {
        headers.insert(MODEL_HEADER, value);
    }
}

/// A 429 the client should not retry until `resets_at`.
fn unavailable_until(message: &str, resets_at: Option<i64>) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        axum::Json(usage_limit_reached_body(message, resets_at)),
    )
        .into_response()
}

fn error(status: StatusCode, message: &str) -> Response {
    (
        status,
        axum::Json(openai_error_body(status.as_u16(), message)),
    )
        .into_response()
}

fn error_detail(status: StatusCode, detail: &str) -> Response {
    error(status, detail)
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn latches_are_cleared_only_from_the_same_machine() {
        assert!(clear_allowed(None));
        assert!(clear_allowed(Some("127.0.0.1:50000".parse().unwrap())));
        assert!(clear_allowed(Some("[::1]:50000".parse().unwrap())));
        assert!(clear_allowed(Some(
            "[::ffff:127.0.0.1]:50000".parse().unwrap()
        )));
        assert!(!clear_allowed(Some("192.168.1.10:50000".parse().unwrap())));
    }

    #[test]
    fn the_dispatch_header_accepts_synchronous_and_background() {
        let mut headers = HeaderMap::new();
        assert_eq!(
            dispatch_preference(&headers),
            Ok(DispatchPreference::Policy)
        );
        headers.insert(DISPATCH_HEADER, HeaderValue::from_static("Synchronous"));
        assert_eq!(
            dispatch_preference(&headers),
            Ok(DispatchPreference::Synchronous)
        );
        headers.insert(DISPATCH_HEADER, HeaderValue::from_static(" background "));
        assert_eq!(
            dispatch_preference(&headers),
            Ok(DispatchPreference::Background)
        );
        headers.insert(DISPATCH_HEADER, HeaderValue::from_static("async"));
        assert_eq!(dispatch_preference(&headers), Err(()));
    }

    #[test]
    fn the_fallback_header_can_keep_a_request_off_openrouter() {
        let mut headers = HeaderMap::new();
        assert_eq!(fallback_allowed(&headers), Ok(true));
        headers.insert(FALLBACK_HEADER, HeaderValue::from_static(" None "));
        assert_eq!(fallback_allowed(&headers), Ok(false));
        headers.insert(FALLBACK_HEADER, HeaderValue::from_static("openrouter"));
        assert_eq!(fallback_allowed(&headers), Ok(true));
        headers.insert(FALLBACK_HEADER, HeaderValue::from_static("off"));
        assert_eq!(fallback_allowed(&headers), Err(()));
    }
}
