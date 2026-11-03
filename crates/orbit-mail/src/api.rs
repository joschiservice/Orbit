//! JSON HTTP API (axum), 127.0.0.1 only by default, bearer-token authenticated
//! (`GET /v1/health` is open). See docs/ARCHITECTURE.md "Mail".

use crate::account::AccountSpec;
use crate::query::QueryError;
use crate::service::{NotFound, Service};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Clone)]
pub struct ApiState {
    pub svc: Arc<Service>,
    pub token: Arc<String>,
}

pub struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        let status = if e.downcast_ref::<NotFound>().is_some() {
            StatusCode::NOT_FOUND
        } else if e.downcast_ref::<QueryError>().is_some() {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::BAD_GATEWAY
        };
        ApiError(status, format!("{e:#}"))
    }
}

type ApiResult<T> = Result<T, ApiError>;

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn auth(State(st): State<ApiState>, req: Request, next: Next) -> Response {
    let ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|t| ct_eq(t.trim().as_bytes(), st.token.as_bytes()))
        .unwrap_or(false);
    if !ok {
        return ApiError(
            StatusCode::UNAUTHORIZED,
            "missing or wrong bearer token".into(),
        )
        .into_response();
    }
    next.run(req).await
}

pub fn router(svc: Arc<Service>, token: String) -> Router {
    let st = ApiState {
        svc,
        token: Arc::new(token),
    };
    let protected = Router::new()
        .route("/v1/accounts", put(put_accounts).get(get_accounts))
        .route("/v1/accounts/{id}/sync", post(sync_one))
        .route("/v1/sync", post(sync_all))
        .route("/v1/search", post(search))
        .route("/v1/messages/{id}", get(message))
        .route("/v1/messages/{id}/attachments/{index}", get(attachment))
        .route("/v1/messages/{id}/raw", get(raw))
        .route("/v1/threads/{id}", get(thread))
        .route("/v1/events", get(events))
        .route_layer(axum::middleware::from_fn_with_state(st.clone(), auth));
    Router::new()
        .route("/v1/health", get(health))
        .merge(protected)
        .with_state(st)
}

async fn health(State(st): State<ApiState>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "accounts_rev": st.svc.accounts_rev(),
        "accounts": st.svc.handles().len(),
        "uptime_secs": (orbit_core::now_ms() - st.svc.started_ms) / 1000,
    }))
}

#[derive(Deserialize)]
struct AccountsBody {
    accounts: Vec<AccountSpec>,
}

async fn put_accounts(
    State(st): State<ApiState>,
    Json(b): Json<AccountsBody>,
) -> ApiResult<Json<Value>> {
    let n = b.accounts.len();
    let rev = st
        .svc
        .set_accounts(b.accounts)
        .map_err(|e| ApiError(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    Ok(Json(json!({"accounts_rev": rev, "accounts": n})))
}

async fn get_accounts(State(st): State<ApiState>) -> Json<Value> {
    Json(
        json!({"accounts": st.svc.statuses(), "accounts_rev": st.svc.accounts_rev(), "semantic": st.svc.semantic_status()}),
    )
}

async fn sync_one(State(st): State<ApiState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let n = st
        .svc
        .request_sync(Some(&id))
        .map_err(|e| ApiError(StatusCode::NOT_FOUND, e.to_string()))?;
    Ok(Json(json!({"requested": n})))
}

async fn sync_all(State(st): State<ApiState>) -> ApiResult<Json<Value>> {
    Ok(Json(json!({"requested": st.svc.request_sync(None)?})))
}

#[derive(Deserialize)]
struct SearchBody {
    q: String,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
    /// `false`: keywords only (default: also by meaning when available).
    #[serde(default)]
    semantic: Option<bool>,
}

async fn search(State(st): State<ApiState>, Json(b): Json<SearchBody>) -> ApiResult<Json<Value>> {
    let r = st
        .svc
        .search_with(
            &b.q,
            b.account.as_deref(),
            b.limit.unwrap_or(20),
            b.offset.unwrap_or(0),
            b.semantic.unwrap_or(true),
        )
        .await?;
    Ok(Json(serde_json::to_value(r).map_err(anyhow::Error::from)?))
}

#[derive(Deserialize)]
struct MessageQuery {
    #[serde(default)]
    max_chars: Option<usize>,
}

async fn message(
    State(st): State<ApiState>,
    Path(id): Path<String>,
    Query(q): Query<MessageQuery>,
) -> ApiResult<Json<Value>> {
    let max = q
        .max_chars
        .unwrap_or(crate::service::DEFAULT_MAX_CHARS)
        .min(1_000_000);
    Ok(Json(st.svc.message(&id, max).await?))
}

fn disposition(filename: &str) -> HeaderValue {
    let ascii: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded: String = url::form_urlencoded::byte_serialize(filename.as_bytes())
        .collect::<String>()
        .replace('+', "%20");
    HeaderValue::from_str(&format!(
        "attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}"
    ))
    .unwrap_or(HeaderValue::from_static("attachment"))
}

async fn attachment(
    State(st): State<ApiState>,
    Path((id, index)): Path<(String, usize)>,
) -> ApiResult<Response> {
    let (info, bytes) = st.svc.attachment(&id, index).await?;
    let mut h = HeaderMap::new();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&info.mime)
            .unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    h.insert(header::CONTENT_DISPOSITION, disposition(&info.filename));
    Ok((h, bytes).into_response())
}

async fn raw(State(st): State<ApiState>, Path(id): Path<String>) -> ApiResult<Response> {
    let bytes = st.svc.raw(&id).await?;
    let mut h = HeaderMap::new();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("message/rfc822"),
    );
    h.insert(
        header::CONTENT_DISPOSITION,
        disposition(&format!("{id}.eml")),
    );
    Ok((h, bytes).into_response())
}

async fn thread(State(st): State<ApiState>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    Ok(Json(st.svc.thread(&id)?))
}

async fn events(State(st): State<ApiState>) -> impl IntoResponse {
    let rx = st.svc.events.subscribe();
    let stream = tokio_stream::wrappers::BroadcastStream::new(rx).filter_map(|r| async move {
        let e = r.ok()?;
        Some(Ok::<_, std::convert::Infallible>(
            Event::default().event(e.name).data(e.data.to_string()),
        ))
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15)))
}
