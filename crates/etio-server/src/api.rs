//! The HTTP API, server-sent events, Prometheus endpoint and web UI.
//!
//! | method & path | purpose |
//! |---|---|
//! | `GET /healthz` | liveness |
//! | `GET /readyz` | readiness (the engine answers) |
//! | `GET /metrics` | Prometheus metrics of the server |
//! | `GET /api/v1/status` | version, clock, counters |
//! | `GET /api/v1/services` | services with their health |
//! | `GET /api/v1/graph` | dependency graph |
//! | `GET /api/v1/series?service=` | series catalogue |
//! | `GET /api/v1/series/values?service=&name=&from=&to=` | series values |
//! | `GET /api/v1/incidents?limit=` | incidents, most recent first |
//! | `GET /api/v1/incidents/{id}` | one incident with its analysis |
//! | `POST /api/v1/incidents/{id}/feedback` | record the confirmed root cause |
//! | `POST /api/v1/analyze` | on-demand root-cause analysis |
//! | `POST /api/v1/alerts/alertmanager` | Prometheus Alertmanager webhook receiver |
//! | `GET /api/v1/events` | server-sent events for incidents |

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use etio_analysis::rca::{Method, RcaConfig};
use etio_core::{Resolution, Timestamp};
use etio_engine::cluster::{Collector, CollectorStats, EdgeStatus};
use etio_engine::{Engine, Event, Incident, IncidentStatus, Silence};
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;

/// Maximum JSON request body size accepted by `/api/v1/*` endpoints.
const MAX_API_BODY_BYTES: usize = 256 << 10;
/// Maximum concurrent `/api/v1/events` SSE subscribers.
const MAX_SSE_SUBSCRIBERS: usize = 64;

use crate::actor::{EngineHandle, wall_now};
use crate::auth::Auth;
use crate::persist::{FeedbackRow, Store};

/// Shared API state.
#[derive(Clone)]
pub struct ApiState {
    /// Engine handle.
    pub engine: EngineHandle,
    /// Durable store (feedback, incident history), if configured.
    pub store: Option<Arc<Store>>,
    /// Authentication.
    pub auth: Arc<Auth>,
    /// Role in a distributed deployment.
    pub role: crate::config::Role,
    /// Cluster collector (present when `role == Role::Core`).
    pub collector: Option<Arc<std::sync::Mutex<Collector>>>,
}

/// An API error rendered as `{"error": "..."}`.
#[derive(Debug)]
pub struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

type ApiResult<T> = Result<Json<T>, ApiError>;

fn unavailable<E: std::fmt::Display>(e: E) -> ApiError {
    ApiError(StatusCode::SERVICE_UNAVAILABLE, e.to_string())
}

#[derive(Serialize)]
struct Status {
    version: &'static str,
    role: crate::config::Role,
    now: i64,
    resolution_s: f64,
    lateness_s: f64,
    series: usize,
    stats: etio_engine::EngineStats,
}

async fn status(State(st): State<ApiState>) -> ApiResult<Status> {
    let role = st.role;
    st.engine
        .with_engine(move |e: &mut Engine| Status {
            version: env!("CARGO_PKG_VERSION"),
            role,
            now: e.now(),
            resolution_s: e.config().resolution.as_secs_f64(),
            lateness_s: e.config().lateness.as_secs_f64(),
            series: e.store().len(),
            stats: e.stats(),
        })
        .await
        .map(Json)
        .map_err(unavailable)
}

#[derive(Serialize)]
struct ServiceView {
    service: String,
    series: usize,
    anomalous: Vec<String>,
}

async fn services(State(st): State<ApiState>) -> ApiResult<Vec<ServiceView>> {
    st.engine
        .with_engine(|e: &mut Engine| {
            let store = e.store();
            let mut by: std::collections::BTreeMap<String, ServiceView> = std::collections::BTreeMap::new();
            for (i, m) in store.all_meta().iter().enumerate() {
                let v = by.entry(m.service.clone()).or_insert_with(|| ServiceView {
                    service: m.service.clone(),
                    series: 0,
                    anomalous: Vec::new(),
                });
                v.series += 1;
                #[allow(clippy::cast_possible_truncation)]
                if store.is_anomalous(i as u32) {
                    v.anomalous.push(m.name.clone());
                }
            }
            by.into_values().collect()
        })
        .await
        .map(Json)
        .map_err(unavailable)
}

#[derive(Serialize)]
struct GraphView {
    nodes: Vec<String>,
    edges: Vec<(String, String, f64)>,
}

async fn graph(State(st): State<ApiState>) -> ApiResult<GraphView> {
    st.engine
        .with_engine(|e: &mut Engine| {
            let g = e.graph();
            GraphView {
                nodes: g.names().to_vec(),
                edges: g.edges().map(|(a, b, w)| (g.name(a).to_owned(), g.name(b).to_owned(), w)).collect(),
            }
        })
        .await
        .map(Json)
        .map_err(unavailable)
}

#[derive(Deserialize)]
struct SeriesQuery {
    service: Option<String>,
}

async fn series(
    State(st): State<ApiState>,
    Query(q): Query<SeriesQuery>,
) -> ApiResult<Vec<etio_engine::store::SeriesMeta>> {
    st.engine
        .with_engine(move |e: &mut Engine| {
            e.store()
                .all_meta()
                .iter()
                .filter(|m| q.service.as_ref().is_none_or(|s| *s == m.service))
                .cloned()
                .collect()
        })
        .await
        .map(Json)
        .map_err(unavailable)
}

#[derive(Deserialize)]
struct ValuesQuery {
    service: String,
    name: String,
    /// Seconds since the epoch (default: one hour before `to`).
    from: Option<f64>,
    /// Seconds since the epoch (default: the latest window).
    to: Option<f64>,
}

#[derive(Serialize)]
struct Values {
    times: Vec<f64>,
    values: Vec<Option<f64>>,
}

async fn values(State(st): State<ApiState>, Query(q): Query<ValuesQuery>) -> Result<Json<Values>, ApiError> {
    if q.from.is_some_and(|v| !v.is_finite()) || q.to.is_some_and(|v| !v.is_finite()) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "from and to must be finite numbers".into()));
    }
    if let (Some(f), Some(t)) = (q.from, q.to)
        && f > t
    {
        return Err(ApiError(StatusCode::BAD_REQUEST, "from must not exceed to".into()));
    }
    if q.service.len() > 256 || q.name.len() > 256 {
        return Err(ApiError(StatusCode::BAD_REQUEST, "service and name must be at most 256 characters".into()));
    }
    let out = st
        .engine
        .with_engine(move |e: &mut Engine| {
            let id = e.store().find(&q.service, &q.name)?;
            let res: Resolution = e.config().resolution();
            let last = e.store().last_window()?;
            let to = q.to.map_or(last, |t| res.window_of(Timestamp::from_secs_f64(t)).0.min(last));
            let span = i64::try_from(e.store().capacity()).unwrap_or(i64::MAX).saturating_sub(1);
            let min_from = to.saturating_sub(span);
            let from = q
                .from
                .map_or(to.saturating_sub(span.min(360)), |f| res.window_of(Timestamp::from_secs_f64(f)).0)
                .max(min_from)
                .min(to);
            let vals = e.store().read(id, from, to);
            Some(Values {
                times: (from..=to).map(|w| res.start_of(etio_core::time::WindowIdx(w)).as_secs_f64()).collect(),
                values: vals.into_iter().map(|v| v.is_finite().then_some(v)).collect(),
            })
        })
        .await
        .map_err(unavailable)?;
    out.map(Json).ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "no such series".into()))
}

#[derive(Serialize)]
struct IncidentSummary {
    id: String,
    status: IncidentStatus,
    start: i64,
    opened_at: i64,
    resolved_at: Option<i64>,
    services: usize,
    top: Option<(String, f64)>,
    analyses: u32,
}

impl From<&Incident> for IncidentSummary {
    fn from(i: &Incident) -> Self {
        Self {
            id: i.id.clone(),
            status: i.status,
            start: i.start,
            opened_at: i.opened_at,
            resolved_at: i.resolved_at,
            services: i.services.len(),
            top: i.top_candidate().map(|(s, p)| (s.to_owned(), p)),
            analyses: i.analyses,
        }
    }
}

#[derive(Deserialize)]
struct IncidentsQuery {
    limit: Option<usize>,
    offset: Option<usize>,
    status: Option<String>,
    service: Option<String>,
    from: Option<f64>,
    to: Option<f64>,
}

async fn incidents(
    State(st): State<ApiState>,
    Query(q): Query<IncidentsQuery>,
) -> Result<Json<Vec<IncidentSummary>>, ApiError> {
    if q.from.is_some_and(|v| !v.is_finite()) || q.to.is_some_and(|v| !v.is_finite()) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "from and to must be finite numbers".into()));
    }
    if let (Some(f), Some(t)) = (q.from, q.to)
        && f > t
    {
        return Err(ApiError(StatusCode::BAD_REQUEST, "from must not exceed to".into()));
    }
    if q.service.as_ref().is_some_and(|s| s.len() > 256) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "service filter exceeds 256 characters".into()));
    }
    if let Some(ref s) = q.status
        && !matches!(s.as_str(), "open" | "resolved")
    {
        return Err(ApiError(StatusCode::BAD_REQUEST, "status must be `open` or `resolved`".into()));
    }
    let limit = q.limit.unwrap_or(50).min(500);
    let offset = q.offset.unwrap_or(0);
    let from_ns = q.from.map(|f| Timestamp::from_secs_f64(f).as_nanos());
    let to_ns = q.to.map(|t| Timestamp::from_secs_f64(t).as_nanos());
    let in_mem: Vec<Incident> =
        st.engine.with_engine(|e: &mut Engine| e.incidents().cloned().collect()).await.map_err(unavailable)?;

    let mut by_id: std::collections::BTreeMap<String, Incident> =
        in_mem.into_iter().map(|i| (i.id.clone(), i)).collect();

    if let Some(store) = st.store.clone() {
        let status_filter = q.status.clone();
        // Pull persisted history (up to 500 matching rows) so incidents evicted
        // from the in-memory ring remain queryable as documented.
        let persisted =
            tokio::task::spawn_blocking(move || store.list_incidents(status_filter.as_deref(), from_ns, to_ns, 500, 0))
                .await
                .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
                .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        for inc in persisted {
            by_id.entry(inc.id.clone()).or_insert(inc);
        }
    }

    let status_want =
        q.status.as_deref().map(|s| if s == "open" { IncidentStatus::Open } else { IncidentStatus::Resolved });
    let service_want = q.service.as_deref().filter(|s| !s.is_empty());
    let mut all: Vec<Incident> = by_id
        .into_values()
        .filter(|i| status_want.is_none_or(|st| i.status == st))
        .filter(|i| from_ns.is_none_or(|f| i.start >= f))
        .filter(|i| to_ns.is_none_or(|t| i.start <= t))
        .filter(|i| {
            service_want.is_none_or(|svc| {
                i.services.contains_key(svc)
                    || i.trigger.iter().any(|t| t == svc)
                    || i.top_candidate().is_some_and(|(top, _)| top == svc)
            })
        })
        .collect();
    all.sort_by(|a, b| b.start.cmp(&a.start).then_with(|| b.id.cmp(&a.id)));
    let page = all.iter().skip(offset).take(limit).map(IncidentSummary::from).collect();
    Ok(Json(page))
}

async fn incident(State(st): State<ApiState>, Path(id): Path<String>) -> Result<Json<Incident>, ApiError> {
    if id.is_empty() || id.len() > 128 {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid incident id".into()));
    }
    let lookup = id.clone();
    let found = st.engine.with_engine(move |e: &mut Engine| e.incident(&lookup).cloned()).await.map_err(unavailable)?;
    if let Some(i) = found {
        return Ok(Json(i));
    }
    if let Some(store) = st.store.clone() {
        let found = tokio::task::spawn_blocking(move || store.incident(&id))
            .await
            .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if let Some(i) = found {
            return Ok(Json(i));
        }
    }
    Err(ApiError(StatusCode::NOT_FOUND, "no such incident".into()))
}

#[derive(Deserialize)]
struct Feedback {
    root_cause: String,
    #[serde(default)]
    comment: String,
}

async fn feedback(
    State(st): State<ApiState>,
    Path(id): Path<String>,
    Json(f): Json<Feedback>,
) -> Result<StatusCode, ApiError> {
    if id.is_empty() || id.len() > 128 {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid incident id".into()));
    }
    if f.root_cause.trim().is_empty() || f.root_cause.len() > 256 || f.comment.len() > 4096 {
        return Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "root_cause must be 1-256 characters, comment at most 4096".into(),
        ));
    }
    let lookup = id.clone();
    let exists =
        st.engine.with_engine(move |e: &mut Engine| e.incident(&lookup).is_some()).await.map_err(unavailable)?;
    let Some(store) = st.store.clone() else {
        return Err(ApiError(StatusCode::NOT_IMPLEMENTED, "feedback needs storage.dir to be configured".into()));
    };
    let root_cause = f.root_cause.trim().to_owned();
    let comment = f.comment;
    let res = tokio::task::spawn_blocking(move || -> Result<bool, anyhow::Error> {
        if !exists && store.incident(&id)?.is_none() {
            return Ok(false);
        }
        store.record_feedback(&id, &root_cause, &comment)?;
        Ok(true)
    })
    .await
    .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if !res {
        return Err(ApiError(StatusCode::NOT_FOUND, "no such incident".into()));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct ReanalyzeRequest {
    /// Ranking method to compare (default: the configured one).
    #[serde(default)]
    method: Option<Method>,
}

async fn reanalyze_incident(
    State(st): State<ApiState>,
    Path(id): Path<String>,
    Json(req): Json<ReanalyzeRequest>,
) -> Result<Json<etio_analysis::RcaResult>, ApiError> {
    if id.is_empty() || id.len() > 128 {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid incident id".into()));
    }
    let lookup = id.clone();
    let found = st.engine.with_engine(move |e: &mut Engine| e.incident(&lookup).cloned()).await.map_err(unavailable)?;
    let inc = match found {
        Some(i) => i,
        None => {
            let Some(store) = st.store.clone() else {
                return Err(ApiError(StatusCode::NOT_FOUND, "no such incident".into()));
            };
            tokio::task::spawn_blocking(move || store.incident(&id))
                .await
                .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
                .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
                .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "no such incident".into()))?
        }
    };
    let result = st
        .engine
        .with_engine(move |e: &mut Engine| {
            let end = inc
                .resolved_at
                .map(|_| inc.last_anomaly_at.saturating_add(e.config().resolution().as_nanos().saturating_mul(2)));
            let input = e.rca_input_between(inc.start, end)?;
            let cfg = RcaConfig { method: req.method.unwrap_or(e.config().rca.method), ..e.config().rca.clone() };
            etio_analysis::rca::analyze(&input, &cfg)
        })
        .await
        .map_err(unavailable)?;
    result.map(Json).map_err(|e| ApiError(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))
}

async fn incident_feedback(
    State(st): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<FeedbackRow>>, ApiError> {
    if id.is_empty() || id.len() > 128 {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid incident id".into()));
    }
    let Some(store) = st.store.clone() else {
        return Ok(Json(Vec::new()));
    };
    let rows = tokio::task::spawn_blocking(move || store.feedback_for(&id))
        .await
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(rows))
}

#[derive(Deserialize)]
struct FeedbackPageQuery {
    limit: Option<usize>,
    offset: Option<usize>,
}

async fn list_feedback(
    State(st): State<ApiState>,
    Query(q): Query<FeedbackPageQuery>,
) -> Result<Json<Vec<FeedbackRow>>, ApiError> {
    let Some(store) = st.store.clone() else {
        return Ok(Json(Vec::new()));
    };
    let limit = q.limit.unwrap_or(100).min(1000);
    let offset = q.offset.unwrap_or(0);
    let rows = tokio::task::spawn_blocking(move || store.feedback_page(limit, offset))
        .await
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(rows))
}

#[derive(Deserialize)]
struct CreateSilence {
    service: String,
    /// Duration of the maintenance silence in seconds (1..=604800).
    duration_s: f64,
    #[serde(default)]
    reason: String,
}

async fn list_silences(State(st): State<ApiState>) -> ApiResult<Vec<Silence>> {
    let now = wall_now();
    st.engine
        .with_engine(move |e: &mut Engine| {
            let at = if e.now() > 0 { e.now() } else { now };
            e.active_silences(at)
        })
        .await
        .map(Json)
        .map_err(unavailable)
}

async fn create_silence(
    State(st): State<ApiState>,
    Json(req): Json<CreateSilence>,
) -> Result<(StatusCode, Json<Silence>), ApiError> {
    let svc = req.service.trim().to_owned();
    if svc.is_empty() || svc.len() > 256 || req.reason.len() > 1024 {
        return Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "service must be 1-256 characters, reason at most 1024".into(),
        ));
    }
    if !(req.duration_s.is_finite() && (1.0..=604_800.0).contains(&req.duration_s)) {
        return Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "duration_s must be between 1 and 604800 seconds".into(),
        ));
    }
    #[allow(clippy::cast_possible_truncation)]
    let dur_ns = (req.duration_s * 1e9).round() as i64;
    let now = wall_now();
    let reason = req.reason;
    let created = st
        .engine
        .with_engine(move |e: &mut Engine| {
            let at = if e.now() > 0 { e.now() } else { now };
            e.add_silence(svc, at, dur_ns, reason)
        })
        .await
        .map_err(unavailable)?;
    created
        .map(|s| (StatusCode::CREATED, Json(s)))
        .ok_or_else(|| ApiError(StatusCode::TOO_MANY_REQUESTS, "maximum number of active silences reached".into()))
}

async fn delete_silence(State(st): State<ApiState>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    if id.is_empty() || id.len() > 128 {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid silence id".into()));
    }
    let removed = st.engine.with_engine(move |e: &mut Engine| e.remove_silence(&id)).await.map_err(unavailable)?;
    if removed { Ok(StatusCode::NO_CONTENT) } else { Err(ApiError(StatusCode::NOT_FOUND, "no such silence".into())) }
}

#[derive(Serialize)]
struct ClusterView {
    role: crate::config::Role,
    next_window: Option<i64>,
    pending_windows: usize,
    stats: Option<CollectorStats>,
    edges: Vec<EdgeStatus>,
}

async fn cluster_status(State(st): State<ApiState>) -> ApiResult<ClusterView> {
    let view = match &st.collector {
        Some(collector) => {
            let c = collector.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            ClusterView {
                role: st.role,
                next_window: c.next_window(),
                pending_windows: c.pending_windows(),
                stats: Some(c.stats()),
                edges: c.edge_statuses(wall_now()),
            }
        }
        None => ClusterView { role: st.role, next_window: None, pending_windows: 0, stats: None, edges: Vec::new() },
    };
    Ok(Json(view))
}

#[derive(Deserialize)]
struct AnalyzeRequest {
    /// Anomaly start, seconds since the epoch.
    anomaly_time: f64,
    /// Ranking method (default: the configured one).
    #[serde(default)]
    method: Option<Method>,
}

async fn analyze(
    State(st): State<ApiState>,
    Json(req): Json<AnalyzeRequest>,
) -> Result<Json<etio_analysis::RcaResult>, ApiError> {
    if !req.anomaly_time.is_finite() {
        return Err(ApiError(StatusCode::BAD_REQUEST, "anomaly_time must be finite".into()));
    }
    let result = st
        .engine
        .with_engine(move |e: &mut Engine| {
            let input = e.rca_input(Timestamp::from_secs_f64(req.anomaly_time).as_nanos())?;
            let cfg = RcaConfig { method: req.method.unwrap_or(e.config().rca.method), ..e.config().rca.clone() };
            etio_analysis::rca::analyze(&input, &cfg)
        })
        .await
        .map_err(unavailable)?;
    result.map(Json).map_err(|e| ApiError(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))
}

/// The part of an Alertmanager webhook payload that matters here.
#[derive(Deserialize)]
struct AlertmanagerPayload {
    alerts: Vec<Alert>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Alert {
    status: String,
    starts_at: String,
    #[serde(default)]
    labels: std::collections::BTreeMap<String, String>,
}

#[derive(Serialize)]
struct AlertAnalysis {
    alert: std::collections::BTreeMap<String, String>,
    starts_at: String,
    ranking: Vec<(String, f64)>,
    error: Option<String>,
}

/// Parses the RFC 3339 timestamps Alertmanager sends (`2024-01-02T03:04:05.678Z`).
fn parse_rfc3339(s: &str) -> Option<f64> {
    let (date, time) = s.split_once(['T', 't', ' '])?;
    let mut d = date.split('-');
    let y: i64 = d.next()?.parse().ok()?;
    let m: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1900..=2200).contains(&y) || !(1..=12).contains(&m) {
        return None;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let max_day = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=max_day).contains(&day) {
        return None;
    }
    let (clock, offset_s) = if let Some(c) = time.strip_suffix(['Z', 'z']) {
        (c, 0i64)
    } else {
        let pos = time.rfind(['+', '-'])?;
        let (c, off) = time.split_at(pos);
        let sign = if off.starts_with('-') { -1 } else { 1 };
        let (oh, om) = off[1..].split_once(':')?;
        let (oh, om): (i64, i64) = (oh.parse().ok()?, om.parse().ok()?);
        if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
            return None;
        }
        (c, sign * (oh * 3600 + om * 60))
    };
    let mut t = clock.split(':');
    let hh: i64 = t.next()?.parse().ok()?;
    let mm: i64 = t.next()?.parse().ok()?;
    let ss_str = t.next()?;
    if t.next().is_some() || !(0..=23).contains(&hh) || !(0..=59).contains(&mm) {
        return None;
    }
    if !ss_str.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let ss: f64 = ss_str.parse().ok()?;
    if !(ss.is_finite() && (0.0..=60.0).contains(&ss)) {
        return None;
    }
    // Days from civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    #[allow(clippy::cast_precision_loss)]
    Some((days * 86_400 + hh * 3600 + mm * 60 - offset_s) as f64 + ss)
}

async fn alertmanager(State(st): State<ApiState>, Json(p): Json<AlertmanagerPayload>) -> ApiResult<Vec<AlertAnalysis>> {
    let mut out = Vec::new();
    for alert in p.alerts.into_iter().filter(|a| a.status == "firing").take(20) {
        let parsed = if alert.starts_at.len() <= 64 { parse_rfc3339(&alert.starts_at) } else { None };
        let Some(t) = parsed else {
            out.push(AlertAnalysis {
                alert: alert.labels,
                starts_at: alert.starts_at.chars().take(64).collect(),
                ranking: vec![],
                error: Some("unparseable startsAt".into()),
            });
            continue;
        };
        let r = st
            .engine
            .with_engine(move |e: &mut Engine| e.analyze_at(Timestamp::from_secs_f64(t).as_nanos()))
            .await
            .map_err(unavailable)?;
        let (ranking, error) = match r {
            Ok(res) => (res.ranking.iter().take(5).map(|x| (x.service.clone(), x.probability)).collect(), None),
            Err(e) => (Vec::new(), Some(e.to_string())),
        };
        out.push(AlertAnalysis { alert: alert.labels, starts_at: alert.starts_at, ranking, error });
    }
    Ok(Json(out))
}

async fn events(
    State(st): State<ApiState>,
    axum::Extension(sse_permits): axum::Extension<Arc<Semaphore>>,
) -> Result<Sse<impl tokio_stream::Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    let permit: OwnedSemaphorePermit = sse_permits
        .try_acquire_owned()
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE, "maximum SSE subscribers reached".into()))?;
    let stream = BroadcastStream::new(st.engine.subscribe()).filter_map(move |msg| {
        let _guard = &permit;
        let event = msg.ok()?;
        let name = match &*event {
            Event::IncidentOpened { .. } => "incident_opened",
            Event::IncidentAnalyzed { .. } => "incident_analyzed",
            Event::IncidentResolved { .. } => "incident_resolved",
        };
        let data = serde_json::to_string(&*event).ok()?;
        Some(Ok(SseEvent::default().event(name).data(data)))
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

async fn metrics(State(st): State<ApiState>) -> Response {
    (
        [(header::CONTENT_TYPE, "application/openmetrics-text; version=1.0.0; charset=utf-8")],
        st.engine.metrics().render(),
    )
        .into_response()
}

async fn ready(State(st): State<ApiState>) -> StatusCode {
    match tokio::time::timeout(Duration::from_secs(2), st.engine.with_engine(|_| ())).await {
        Ok(Ok(())) => StatusCode::OK,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

/// Adds defensive HTTP security headers to every API and UI response.
async fn security_headers(req: Request, next: Next) -> Response {
    let is_api = req.uri().path().starts_with("/api/");
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'",
        ),
    );
    if is_api {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    resp
}

/// Builds the API router, optionally serving the web UI from `ui_dir`.
pub fn router(state: ApiState, ui_dir: Option<PathBuf>) -> Router {
    let api = Router::new()
        .route("/status", get(status))
        .route("/cluster", get(cluster_status))
        .route("/services", get(services))
        .route("/graph", get(graph))
        .route("/series", get(series))
        .route("/series/values", get(values))
        .route("/incidents", get(incidents))
        .route("/incidents/{id}", get(incident))
        .route("/incidents/{id}/feedback", get(incident_feedback).post(feedback))
        .route("/incidents/{id}/reanalyze", post(reanalyze_incident))
        .route("/feedback", get(list_feedback))
        .route("/silences", get(list_silences).post(create_silence))
        .route("/silences/{id}", delete(delete_silence))
        .route("/analyze", post(analyze))
        .route("/alerts/alertmanager", post(alertmanager))
        .route("/events", get(events))
        .layer(axum::Extension(Arc::new(Semaphore::new(MAX_SSE_SUBSCRIBERS))))
        .layer(DefaultBodyLimit::max(MAX_API_BODY_BYTES))
        .route_layer(axum::middleware::from_fn_with_state(state.auth.clone(), crate::auth::require_read));
    let mut app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(ready))
        .route("/metrics", get(metrics))
        .nest("/api/v1", api)
        .with_state(state);
    if let Some(dir) = ui_dir {
        let index = dir.join("index.html");
        app = app.fallback_service(
            tower_http::services::ServeDir::new(dir).fallback(tower_http::services::ServeFile::new(index)),
        );
    }
    app.layer(axum::middleware::from_fn(security_headers)).layer(tower_http::trace::TraceLayer::new_for_http())
}

#[cfg(test)]
mod tests {
    use super::parse_rfc3339;

    #[test]
    fn parses_alertmanager_timestamps() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(parse_rfc3339("1970-01-01t00:00:00z"), Some(0.0));
        assert_eq!(parse_rfc3339("2024-01-02T03:04:05Z"), Some(1_704_164_645.0));
        let frac = parse_rfc3339("2024-01-02T03:04:05.5+01:00").unwrap();
        assert!((frac - (1_704_164_645.5 - 3600.0)).abs() < 1e-9);
        for bad in [
            "yesterday",
            "2024-13-01T00:00:00Z",
            "2024-02-30T00:00:00Z",
            "2024-01-01T25:00:00Z",
            "2024-01-01T00:00:NaNZ",
            "999999999-01-01T00:00:00Z",
            "2024-01-01-extraT00:00:00Z",
        ] {
            assert_eq!(parse_rfc3339(bad), None, "{bad}");
        }
    }
}
