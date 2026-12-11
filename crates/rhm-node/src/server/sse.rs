//! Legacy SSE session registry and Streamable HTTP SSE grace buffer with
//! `Last-Event-ID` replay.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, Extensions, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::stream::{self, Stream};
use rhm_core::protocol::JsonRpcResponse;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

use super::auth::peer_addr_from_extensions;
use super::web::{health_payload, web_app_response_with_peer};
use super::{lock_sessions, AppState, MCP_SESSION_HEADER};

pub(super) const SESSION_CHANNEL_CAPACITY: usize = 64;
pub(super) const MAX_SESSIONS: usize = 256;
const MAX_ACTIVE_SSE_STREAMS: usize = 64;
/// Detached sessions kept alive for a short grace period so a dropped SSE
/// connection can reconnect without receiving `404 Not Found`. This cap is a
/// hard bound independent of the total session cap.
pub(super) const MAX_DETACHED_SESSIONS: usize = 64;
pub(super) const SESSION_DETACH_GRACE: Duration = Duration::from_secs(300);
const SESSION_REAPER_INTERVAL: Duration = Duration::from_secs(15);
pub(super) const SESSION_IDLE_TTL: Duration = Duration::from_secs(30 * 60);
/// Keep-alive SSE comment cadence for upgraded Streamable HTTP `POST /mcp`
/// `tools/call` responses so proxies and clients keep idle connections open.
pub(super) const STREAMABLE_HTTP_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// Default grace period for retaining completed Streamable HTTP SSE streams
/// for `Last-Event-ID` replay (5 minutes).
pub(super) const DEFAULT_STREAMABLE_SSE_GRACE_TTL: Duration = Duration::from_secs(300);
/// Hard upper cap for the Streamable HTTP SSE grace period (10 minutes).
pub(super) const MAX_STREAMABLE_SSE_GRACE_TTL: Duration = Duration::from_secs(600);
pub(super) const MAX_BUFFERED_STREAMABLE_STREAMS: usize = 64;
pub(super) const MAX_BUFFERED_STREAMS_PER_SESSION: usize = 16;
pub(super) const MAX_BUFFERED_EVENTS_PER_STREAM: usize = 128;

pub(crate) struct SsePayload {
    pub event: Option<&'static str>,
    pub data: String,
}

pub(crate) struct SessionEntry {
    pub tx: mpsc::Sender<SsePayload>,
    pub rx: Option<mpsc::Receiver<SsePayload>>,
    pub streaming: bool,
    pub created_at: Instant,
    pub last_seen: Instant,
    pub generation: u64,
    /// Set when the active stream drops. While set, the entry is kept for
    /// [`SESSION_DETACH_GRACE`] so a transient TCP/proxy drop can reconnect.
    pub detached_at: Option<Instant>,
}

/// Removes an SSE session from the registry when its response stream is dropped.
pub(super) struct SessionGuard {
    id: String,
    pub(super) generation: u64,
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
}

impl SessionGuard {
    fn new(
        id: String,
        generation: u64,
        sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    ) -> Self {
        Self {
            id,
            generation,
            sessions,
        }
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let mut sessions = lock_sessions(&self.sessions);
        let now = Instant::now();
        {
            // Only act on the exact session incarnation this guard represents.
            // A stale guard (superseded by a soft reconnect) must not delete or
            // detach the newer stream, and a recreated session under the same
            // id must be left untouched too.
            let Some(entry) = sessions.get_mut(&self.id) else {
                return;
            };
            if entry.generation != self.generation || !entry.streaming {
                return;
            }
            entry.streaming = false;
            entry.detached_at = Some(now);
            entry.last_seen = now;
            // Replace the dead channel so a reconnect within the grace period
            // can attach without waiting for the old receiver to be polled.
            let (tx, rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
            entry.tx = tx;
            entry.rx = Some(rx);
        }
        // The grace period never raises the session cap: evict the oldest
        // detached sessions immediately when churn crosses the hard limit.
        evict_excess_detached_sessions(&mut sessions, MAX_DETACHED_SESSIONS);
    }
}

/// Reserves one slot in the bounded active-SSE-stream pool and releases it when
/// the response stream (and therefore this guard) is dropped.
struct SseStreamGuard(Arc<AtomicUsize>);

impl SseStreamGuard {
    /// Acquire a slot in the bounded active-stream pool.
    ///
    /// `replacing_existing` is set for a soft reconnect that supersedes an
    /// active stream for the same session: that stream's slot is already
    /// counted and its guard releases it when the superseded stream drops, so
    /// the replacement must be admitted even at the cap. Net-new streams keep
    /// using the strict compare-exchange path and remain capped at
    /// [`MAX_ACTIVE_SSE_STREAMS`].
    fn acquire(counter: Arc<AtomicUsize>, replacing_existing: bool) -> Option<Self> {
        if replacing_existing {
            counter.fetch_add(1, Ordering::AcqRel);
            return Some(Self(counter));
        }
        let mut active = counter.load(Ordering::Acquire);
        loop {
            if active >= MAX_ACTIVE_SSE_STREAMS {
                return None;
            }
            match counter.compare_exchange_weak(
                active,
                active + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self(counter)),
                Err(next) => active = next,
            }
        }
    }
}

impl Drop for SseStreamGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) fn broadcast_tools_list_changed(sessions: &Mutex<HashMap<String, SessionEntry>>) {
    let notification = json!({
        "jsonrpc": "2.0",
        "method": "notifications/tools/list_changed"
    })
    .to_string();
    let senders: Vec<mpsc::Sender<SsePayload>> = lock_sessions(sessions)
        .values()
        .filter(|entry| entry.streaming)
        .map(|entry| entry.tx.clone())
        .collect();
    for sender in senders {
        let _ = sender.try_send(SsePayload {
            event: None,
            data: notification.clone(),
        });
    }
}

fn new_session_id() -> String {
    Uuid::new_v4().to_string()
}

pub(super) fn session_id_from(
    headers: &HeaderMap,
    params: &HashMap<String, String>,
) -> Option<String> {
    headers
        .get(MCP_SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .or_else(|| {
            params
                .get("session_id")
                .or_else(|| params.get("sessionId"))
                .map(String::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        })
}

pub(super) fn next_session_generation() -> u64 {
    static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
    NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
}

pub(super) fn prune_stale_sessions(sessions: &mut HashMap<String, SessionEntry>, now: Instant) {
    // Active streams are never pruned. Detached sessions get a short grace
    // period; sessions that never started streaming expire after the idle TTL.
    sessions.retain(|_, entry| {
        if entry.streaming {
            return true;
        }
        if let Some(detached_at) = entry.detached_at {
            return now.saturating_duration_since(detached_at) < SESSION_DETACH_GRACE;
        }
        now.saturating_duration_since(entry.last_seen) < SESSION_IDLE_TTL
    });
}

/// Evict the least-recently-seen non-streaming session. Returns false when
/// every remaining session is an active stream, which must never be pruned.
fn evict_oldest_idle_session(sessions: &mut HashMap<String, SessionEntry>) -> bool {
    let oldest = sessions
        .iter()
        .filter(|(_, entry)| !entry.streaming)
        .min_by_key(|(_, entry)| (entry.last_seen, entry.created_at))
        .map(|(id, _)| id.clone());
    match oldest {
        Some(id) => sessions.remove(&id).is_some(),
        None => false,
    }
}

/// Evict the oldest detached sessions once their count exceeds `max`.
///
/// This is the hard memory/channel bound for the grace period: even sustained
/// connection churn can never keep more than `max` detached sessions alive.
fn evict_excess_detached_sessions(sessions: &mut HashMap<String, SessionEntry>, max: usize) {
    let mut detached: Vec<(String, Instant)> = sessions
        .iter()
        .filter_map(|(id, entry)| {
            if entry.streaming {
                return None;
            }
            entry
                .detached_at
                .map(|detached_at| (id.clone(), detached_at))
        })
        .collect();
    if detached.len() <= max {
        return;
    }
    let excess = detached.len() - max;
    detached.sort_by_key(|(_, detached_at)| *detached_at);
    for (id, _) in detached.into_iter().take(excess) {
        sessions.remove(&id);
    }
}

/// Periodic maintenance: expire detached sessions past the grace period,
/// prune idle non-streaming registry entries, and expire buffered Streamable
/// HTTP SSE streams past their grace TTL.
pub(super) fn reap_sessions(sessions: &Mutex<HashMap<String, SessionEntry>>, now: Instant) {
    let mut sessions = lock_sessions(sessions);
    prune_stale_sessions(&mut sessions, now);
    evict_excess_detached_sessions(&mut sessions, MAX_DETACHED_SESSIONS);
}

/// Lightweight periodic reaper so detached sessions (and their channels) and
/// expired Streamable HTTP grace buffers never leak when clients disappear.
pub(super) async fn run_session_reaper(
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    streamable_sse_buffer: Arc<StreamableSseBuffer>,
    mut stop_rx: oneshot::Receiver<()>,
) {
    let mut ticker = tokio::time::interval(SESSION_REAPER_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = &mut stop_rx => break,
            _ = ticker.tick() => {
                let now = Instant::now();
                reap_sessions(&sessions, now);
                streamable_sse_buffer.prune_expired(now);
            }
        }
    }
}

/// Create a session (or reuse an existing server-issued one) for `initialize`.
///
/// A client-supplied `Mcp-Session-Id` is only honored when the server already
/// knows it. Any other value is discarded and replaced with a fresh UUID v4 so
/// callers cannot fixate or guess a brand-new session id.
pub(super) fn ensure_session(state: &AppState, preferred: Option<String>) -> String {
    let mut sessions = lock_sessions(&state.sessions);
    let now = Instant::now();

    prune_stale_sessions(&mut sessions, now);

    if let Some((id, entry)) = preferred
        .as_deref()
        .and_then(|id| sessions.get_mut(id).map(|entry| (id.to_string(), entry)))
    {
        entry.last_seen = now;
        return id;
    }

    while sessions.len() >= MAX_SESSIONS && evict_oldest_idle_session(&mut sessions) {}
    evict_excess_detached_sessions(&mut sessions, MAX_DETACHED_SESSIONS);

    let id = loop {
        let candidate = new_session_id();
        if !sessions.contains_key(&candidate) {
            break candidate;
        }
    };

    let (tx, rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
    sessions.insert(
        id.clone(),
        SessionEntry {
            tx,
            rx: Some(rx),
            streaming: false,
            created_at: now,
            last_seen: now,
            generation: next_session_generation(),
            detached_at: None,
        },
    );
    id
}

#[cfg(test)]
#[allow(clippy::type_complexity)]
pub(super) fn attach_sse(
    state: &AppState,
    preferred: Option<String>,
) -> Result<
    (
        String,
        mpsc::Sender<SsePayload>,
        mpsc::Receiver<SsePayload>,
        SessionGuard,
    ),
    StatusCode,
> {
    if let Some(id) = preferred.filter(|id| !id.is_empty()) {
        let now = Instant::now();
        let (tx, rx, generation) = {
            let mut sessions = lock_sessions(&state.sessions);
            prune_stale_sessions(&mut sessions, now);
            let Some(entry) = sessions.get_mut(&id) else {
                return Err(StatusCode::NOT_FOUND);
            };

            if entry.streaming {
                // Soft reconnect: supersede the (possibly half-open) stream by
                // bumping the generation and replacing the channel. Dropping
                // the old sender closes the old receiver cleanly, terminating
                // the superseded stream whose stale guard becomes a no-op.
                let generation = next_session_generation();
                let (new_tx, new_rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
                entry.tx = new_tx;
                entry.rx = None;
                entry.streaming = true;
                entry.detached_at = None;
                entry.last_seen = now;
                entry.generation = generation;
                (entry.tx.clone(), new_rx, generation)
            } else {
                // Fresh, detached-within-grace, or previously initialized
                // session: reuse its channel when available. Every stream
                // incarnation gets a unique generation so a guard from a
                // superseded incarnation can never detach this one.
                let generation = next_session_generation();
                entry.generation = generation;
                let rx = match entry.rx.take() {
                    Some(rx) => rx,
                    None => {
                        let (new_tx, new_rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
                        entry.tx = new_tx;
                        new_rx
                    }
                };
                entry.streaming = true;
                entry.detached_at = None;
                entry.last_seen = now;
                (entry.tx.clone(), rx, generation)
            }
        };
        let guard = SessionGuard::new(id.clone(), generation, Arc::clone(&state.sessions));
        return Ok((id, tx, rx, guard));
    }

    let id = new_session_id();
    let now = Instant::now();
    let generation = next_session_generation();
    let (tx, rx) = {
        let mut sessions = lock_sessions(&state.sessions);
        prune_stale_sessions(&mut sessions, now);
        while sessions.len() >= MAX_SESSIONS && evict_oldest_idle_session(&mut sessions) {}
        if sessions.len() >= MAX_SESSIONS {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        let (tx, rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
        sessions.insert(
            id.clone(),
            SessionEntry {
                tx: tx.clone(),
                rx: None,
                streaming: true,
                created_at: now,
                last_seen: now,
                generation,
                detached_at: None,
            },
        );
        (tx, rx)
    };

    let guard = SessionGuard::new(id.clone(), generation, Arc::clone(&state.sessions));
    Ok((id, tx, rx, guard))
}

fn payload_to_event(payload: SsePayload) -> Event {
    let event = Event::default().data(payload.data);
    match payload.event {
        Some(name) => event.event(name),
        None => event,
    }
}

fn sse_stream(
    rx: mpsc::Receiver<SsePayload>,
    session_guard: SessionGuard,
    stream_guard: SseStreamGuard,
) -> impl Stream<Item = Result<Event, Infallible>> + Send + 'static {
    stream::unfold(
        (rx, session_guard, stream_guard),
        |(mut rx, session_guard, stream_guard)| async move {
            match rx.recv().await {
                Some(payload) => {
                    let event = Ok::<Event, Infallible>(payload_to_event(payload));
                    Some((event, (rx, session_guard, stream_guard)))
                }
                None => None,
            }
        },
    )
}

#[allow(clippy::type_complexity)]
fn attach_sse_guarded(
    state: &AppState,
    preferred: Option<String>,
) -> Result<
    (
        String,
        mpsc::Sender<SsePayload>,
        mpsc::Receiver<SsePayload>,
        SessionGuard,
        SseStreamGuard,
    ),
    StatusCode,
> {
    // Acquire the active-stream slot while holding the session mutex so
    // `replacing_existing` cannot race with concurrent reconnects or disconnects.
    if let Some(id) = preferred.filter(|id| !id.is_empty()) {
        let now = Instant::now();
        let (tx, rx, generation, stream_guard) = {
            let mut sessions = lock_sessions(&state.sessions);
            prune_stale_sessions(&mut sessions, now);
            let Some(entry) = sessions.get_mut(&id) else {
                return Err(StatusCode::NOT_FOUND);
            };
            let replacing_existing = entry.streaming;
            let Some(stream_guard) =
                SseStreamGuard::acquire(Arc::clone(&state.active_sse_streams), replacing_existing)
            else {
                return Err(StatusCode::TOO_MANY_REQUESTS);
            };

            if entry.streaming {
                let generation = next_session_generation();
                let (new_tx, new_rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
                entry.tx = new_tx;
                entry.rx = None;
                entry.streaming = true;
                entry.detached_at = None;
                entry.last_seen = now;
                entry.generation = generation;
                (entry.tx.clone(), new_rx, generation, stream_guard)
            } else {
                let generation = next_session_generation();
                entry.generation = generation;
                let rx = match entry.rx.take() {
                    Some(rx) => rx,
                    None => {
                        let (new_tx, new_rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
                        entry.tx = new_tx;
                        new_rx
                    }
                };
                entry.streaming = true;
                entry.detached_at = None;
                entry.last_seen = now;
                (entry.tx.clone(), rx, generation, stream_guard)
            }
        };
        let guard = SessionGuard::new(id.clone(), generation, Arc::clone(&state.sessions));
        return Ok((id, tx, rx, guard, stream_guard));
    }

    let id = new_session_id();
    let now = Instant::now();
    let generation = next_session_generation();
    let (tx, rx, stream_guard) = {
        let mut sessions = lock_sessions(&state.sessions);
        prune_stale_sessions(&mut sessions, now);
        while sessions.len() >= MAX_SESSIONS && evict_oldest_idle_session(&mut sessions) {}
        if sessions.len() >= MAX_SESSIONS {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        let Some(stream_guard) =
            SseStreamGuard::acquire(Arc::clone(&state.active_sse_streams), false)
        else {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        };
        let (tx, rx) = mpsc::channel(SESSION_CHANNEL_CAPACITY);
        sessions.insert(
            id.clone(),
            SessionEntry {
                tx: tx.clone(),
                rx: None,
                streaming: true,
                created_at: now,
                last_seen: now,
                generation,
                detached_at: None,
            },
        );
        (tx, rx, stream_guard)
    };

    let guard = SessionGuard::new(id.clone(), generation, Arc::clone(&state.sessions));
    Ok((id, tx, rx, guard, stream_guard))
}

fn sse_response(state: &AppState, endpoint_path: &str, preferred: Option<String>) -> Response {
    match attach_sse_guarded(state, preferred) {
        Ok((id, tx, rx, session_guard, stream_guard)) => {
            let endpoint = format!("{endpoint_path}?session_id={id}");
            let _ = tx.try_send(SsePayload {
                event: Some("endpoint"),
                data: endpoint,
            });
            let stream = sse_stream(rx, session_guard, stream_guard);
            Sse::new(stream)
                .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
                .into_response()
        }
        Err(status) => {
            let message = if status == StatusCode::NOT_FOUND {
                "unknown MCP session"
            } else if status == StatusCode::CONFLICT {
                "MCP session is already streaming"
            } else if status == StatusCode::TOO_MANY_REQUESTS {
                "too many active SSE streams"
            } else {
                "cannot open event stream"
            };
            (status, Json(json!({ "error": message }))).into_response()
        }
    }
}

pub(super) async fn sse_messages(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if crate::landing::is_browser(&headers) {
        return web_app_response_with_peer(
            &state,
            &headers,
            &params,
            true,
            peer_addr_from_extensions(&extensions),
        );
    }
    sse_response(&state, "/messages", session_id_from(&headers, &params))
}

pub(super) fn accepts_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| accept.to_ascii_lowercase().contains("text/event-stream"))
}

pub(super) async fn sse_mcp(
    State(state): State<AppState>,
    extensions: Extensions,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if crate::landing::is_browser(&headers) {
        return web_app_response_with_peer(
            &state,
            &headers,
            &params,
            true,
            peer_addr_from_extensions(&extensions),
        );
    }
    let requested_session = session_id_from(&headers, &params);
    if let Some(last_event_id) = last_event_id_from(&headers) {
        return replay_sse_response(
            &state,
            requested_session.as_deref(),
            &last_event_id,
            STREAMABLE_HTTP_KEEP_ALIVE_INTERVAL,
        );
    }
    if accepts_event_stream(&headers) {
        sse_response(&state, "/mcp", requested_session)
    } else {
        Json(health_payload(&state)).into_response()
    }
}

pub(super) async fn delete_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(id) = session_id_from(&headers, &params) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing Mcp-Session-Id header" })),
        )
            .into_response();
    };

    let removed = lock_sessions(&state.sessions).remove(&id).is_some();
    state.streamable_sse_buffer.remove_session(&id);
    if removed {
        (
            StatusCode::OK,
            Json(json!({ "ok": true, "closed": true, "session_id": id })),
        )
            .into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "ok": false, "error": "unknown session", "session_id": id })),
        )
            .into_response()
    }
}

pub(super) fn forward_to_session(state: &AppState, session_id: &str, body: &str) {
    let sender = lock_sessions(&state.sessions)
        .get(session_id)
        .filter(|entry| entry.streaming)
        .map(|entry| entry.tx.clone());
    if let Some(sender) = sender {
        let _ = sender.try_send(SsePayload {
            event: None,
            data: body.to_string(),
        });
    }
}

/// Whether `session_id` names a registry entry with a live SSE stream attached.
pub(super) fn session_is_streaming(
    sessions: &Mutex<HashMap<String, SessionEntry>>,
    session_id: &str,
) -> bool {
    lock_sessions(sessions)
        .get(session_id)
        .is_some_and(|entry| entry.streaming)
}

// ---------------------------------------------------------------------------
// Streamable HTTP SSE grace buffer & Last-Event-ID replay
// ---------------------------------------------------------------------------

pub(super) fn configured_sse_grace_ttl() -> Duration {
    std::env::var("RHM_SSE_GRACE_SECS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .map(|secs| Duration::from_secs(secs.clamp(1, MAX_STREAMABLE_SSE_GRACE_TTL.as_secs())))
        .unwrap_or(DEFAULT_STREAMABLE_SSE_GRACE_TTL)
}

pub(super) fn last_event_id_from(headers: &HeaderMap) -> Option<String> {
    headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

pub(super) fn parse_last_event_id(raw: &str) -> Option<(&str, u64)> {
    let (stream_id, seq_str) = raw.trim().rsplit_once(':')?;
    if stream_id.is_empty() || seq_str.is_empty() {
        return None;
    }
    let seq = seq_str.parse::<u64>().ok()?;
    Some((stream_id, seq))
}

#[derive(Debug, Clone)]
pub(super) struct BufferedSseEvent {
    pub seq: u64,
    pub event: &'static str,
    pub data: String,
}

impl BufferedSseEvent {
    fn format_sse_frame(&self, stream_id: &str) -> String {
        format!(
            "id: {stream_id}:{}\nevent: {}\ndata: {}\n\n",
            self.seq, self.event, self.data
        )
    }
}

struct BufferedStreamInner {
    session_id: Option<String>,
    events: VecDeque<BufferedSseEvent>,
    next_seq: u64,
    completed: bool,
    created_at: Instant,
    last_activity: Instant,
    completed_at: Option<Instant>,
}

pub(super) struct BufferedStreamHandle {
    pub(super) stream_id: String,
    inner: Mutex<BufferedStreamInner>,
    watch_tx: watch::Sender<u64>,
}

impl BufferedStreamHandle {
    fn lock_inner(&self) -> std::sync::MutexGuard<'_, BufferedStreamInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn events_after(&self, after_seq: u64) -> (Vec<BufferedSseEvent>, bool) {
        let inner = self.lock_inner();
        let events = inner
            .events
            .iter()
            .filter(|ev| ev.seq > after_seq)
            .cloned()
            .collect();
        (events, inner.completed)
    }

    fn metadata_snapshot(&self) -> (Option<String>, bool, Instant, Instant, Option<Instant>) {
        let inner = self.lock_inner();
        (
            inner.session_id.clone(),
            inner.completed,
            inner.created_at,
            inner.last_activity,
            inner.completed_at,
        )
    }

    fn is_expired(&self, now: Instant, grace_ttl: Duration) -> bool {
        let inner = self.lock_inner();
        inner
            .completed_at
            .is_some_and(|completed_at| now.saturating_duration_since(completed_at) >= grace_ttl)
    }
}

/// Bounded, thread-safe buffer retaining Streamable HTTP `POST /mcp` `tools/call`
/// SSE events and final JSON-RPC responses during a grace window so clients
/// that disconnect mid-stream can reconnect via `Last-Event-ID`.
pub(crate) struct StreamableSseBuffer {
    grace_ttl: Duration,
    max_streams: usize,
    max_per_session: usize,
    max_events_per_stream: usize,
    streams: Mutex<HashMap<String, Arc<BufferedStreamHandle>>>,
}

impl Default for StreamableSseBuffer {
    fn default() -> Self {
        Self::new(configured_sse_grace_ttl())
    }
}

impl StreamableSseBuffer {
    pub(super) fn new(grace_ttl: Duration) -> Self {
        Self::with_limits(
            grace_ttl,
            MAX_BUFFERED_STREAMABLE_STREAMS,
            MAX_BUFFERED_STREAMS_PER_SESSION,
            MAX_BUFFERED_EVENTS_PER_STREAM,
        )
    }

    pub(super) fn with_limits(
        grace_ttl: Duration,
        max_streams: usize,
        max_per_session: usize,
        max_events_per_stream: usize,
    ) -> Self {
        Self {
            grace_ttl: grace_ttl.min(MAX_STREAMABLE_SSE_GRACE_TTL),
            max_streams: max_streams.max(1),
            max_per_session: max_per_session.max(1),
            max_events_per_stream: max_events_per_stream.max(1),
            streams: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub(super) fn grace_ttl(&self) -> Duration {
        self.grace_ttl
    }

    fn lock_streams(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, Arc<BufferedStreamHandle>>> {
        self.streams
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn prune_expired_locked(
        streams: &mut HashMap<String, Arc<BufferedStreamHandle>>,
        now: Instant,
        grace_ttl: Duration,
    ) {
        streams.retain(|_, handle| !handle.is_expired(now, grace_ttl));
    }

    fn eviction_sort_key(handle: &BufferedStreamHandle) -> (bool, Instant, Instant, Instant) {
        let (_, completed, created_at, last_activity, completed_at) = handle.metadata_snapshot();
        // Prefer evicting completed streams before active in-flight ones.
        (
            !completed,
            completed_at.unwrap_or(last_activity),
            last_activity,
            created_at,
        )
    }

    fn evict_session_excess_locked(
        streams: &mut HashMap<String, Arc<BufferedStreamHandle>>,
        session_id: &str,
        max_per_session: usize,
    ) {
        loop {
            let mut matching: Vec<(String, (bool, Instant, Instant, Instant))> = streams
                .iter()
                .filter_map(|(id, handle)| {
                    let (sid, _, _, _, _) = handle.metadata_snapshot();
                    if sid.as_deref() == Some(session_id) {
                        Some((id.clone(), Self::eviction_sort_key(handle)))
                    } else {
                        None
                    }
                })
                .collect();
            if matching.len() < max_per_session {
                break;
            }
            matching.sort_by_key(|(_, key)| *key);
            if let Some((oldest_id, _)) = matching.into_iter().next() {
                streams.remove(&oldest_id);
            } else {
                break;
            }
        }
    }

    fn evict_global_excess_locked(
        streams: &mut HashMap<String, Arc<BufferedStreamHandle>>,
        max_streams: usize,
    ) {
        while streams.len() >= max_streams {
            let oldest = streams
                .iter()
                .min_by_key(|(_, handle)| Self::eviction_sort_key(handle))
                .map(|(id, _)| id.clone());
            match oldest {
                Some(id) => {
                    streams.remove(&id);
                }
                None => break,
            }
        }
    }

    pub(super) fn create_stream(&self, session_id: Option<String>) -> Arc<BufferedStreamHandle> {
        let now = Instant::now();
        let mut streams = self.lock_streams();
        Self::prune_expired_locked(&mut streams, now, self.grace_ttl);
        if let Some(ref sid) = session_id {
            Self::evict_session_excess_locked(&mut streams, sid, self.max_per_session);
        }
        Self::evict_global_excess_locked(&mut streams, self.max_streams);

        let stream_id = loop {
            let candidate = Uuid::new_v4().simple().to_string();
            if !streams.contains_key(&candidate) {
                break candidate;
            }
        };
        let (watch_tx, _watch_rx) = watch::channel(0u64);
        let handle = Arc::new(BufferedStreamHandle {
            stream_id: stream_id.clone(),
            inner: Mutex::new(BufferedStreamInner {
                session_id,
                events: VecDeque::new(),
                next_seq: 1,
                completed: false,
                created_at: now,
                last_activity: now,
                completed_at: None,
            }),
            watch_tx,
        });
        streams.insert(stream_id, Arc::clone(&handle));
        handle
    }

    pub(super) fn push_event(
        &self,
        handle: &BufferedStreamHandle,
        event: &'static str,
        data: String,
    ) -> u64 {
        let seq = {
            let mut inner = handle.lock_inner();
            let seq = inner.next_seq;
            inner.next_seq = inner.next_seq.saturating_add(1);
            inner.last_activity = Instant::now();
            while inner.events.len() >= self.max_events_per_stream {
                inner.events.pop_front();
            }
            inner
                .events
                .push_back(BufferedSseEvent { seq, event, data });
            seq
        };
        handle.watch_tx.send_modify(|v| *v = v.wrapping_add(1));
        seq
    }

    pub(super) fn mark_completed(&self, handle: &BufferedStreamHandle) {
        {
            let mut inner = handle.lock_inner();
            let now = Instant::now();
            inner.completed = true;
            inner.last_activity = now;
            if inner.completed_at.is_none() {
                inner.completed_at = Some(now);
            }
        }
        handle.watch_tx.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub(super) fn lookup_for_replay(
        &self,
        stream_id: &str,
        session_id: Option<&str>,
    ) -> Option<Arc<BufferedStreamHandle>> {
        let now = Instant::now();
        let mut streams = self.lock_streams();
        Self::prune_expired_locked(&mut streams, now, self.grace_ttl);
        let handle = streams.get(stream_id).cloned()?;
        let (owner_session, _, _, _, _) = handle.metadata_snapshot();
        if owner_session.as_deref() != session_id {
            return None;
        }
        Some(handle)
    }

    pub(super) fn prune_expired(&self, now: Instant) {
        let mut streams = self.lock_streams();
        Self::prune_expired_locked(&mut streams, now, self.grace_ttl);
    }

    pub(super) fn remove_session(&self, session_id: &str) {
        let mut streams = self.lock_streams();
        streams.retain(|_, handle| {
            let (owner, _, _, _, _) = handle.metadata_snapshot();
            owner.as_deref() != Some(session_id)
        });
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.lock_streams().len()
    }

    #[cfg(test)]
    pub(super) fn session_stream_count(&self, session_id: &str) -> usize {
        self.lock_streams()
            .values()
            .filter(|handle| {
                let (owner, _, _, _, _) = handle.metadata_snapshot();
                owner.as_deref() == Some(session_id)
            })
            .count()
    }
}

struct BufferedSseStreamState {
    handle: Arc<BufferedStreamHandle>,
    watch_rx: watch::Receiver<u64>,
    cursor_seq: u64,
    pending: VecDeque<BufferedSseEvent>,
    emit_priming: bool,
    ticker: tokio::time::Interval,
    done: bool,
    _stream_guard: Option<SseStreamGuard>,
}

fn buffered_sse_stream_response(
    handle: Arc<BufferedStreamHandle>,
    after_seq: u64,
    emit_priming: bool,
    requested_session: Option<&str>,
    keep_alive_interval: Duration,
    stream_guard: Option<SseStreamGuard>,
) -> Response {
    let watch_rx = handle.watch_tx.subscribe();
    let start = tokio::time::Instant::now() + keep_alive_interval;
    let mut ticker = tokio::time::interval_at(start, keep_alive_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let initial_state = BufferedSseStreamState {
        handle,
        watch_rx,
        cursor_seq: after_seq,
        pending: VecDeque::new(),
        emit_priming,
        ticker,
        done: false,
        _stream_guard: stream_guard,
    };

    let stream = stream::unfold(initial_state, |mut st| async move {
        if st.done {
            return None;
        }
        if st.emit_priming {
            st.emit_priming = false;
            let frame = format!("id: {}:0\n\n", st.handle.stream_id).into_bytes();
            return Some((Ok::<Vec<u8>, Infallible>(frame), st));
        }
        if let Some(ev) = st.pending.pop_front() {
            st.cursor_seq = ev.seq;
            let frame = ev.format_sse_frame(&st.handle.stream_id).into_bytes();
            return Some((Ok::<Vec<u8>, Infallible>(frame), st));
        }
        loop {
            let _ = st.watch_rx.borrow_and_update();
            let (events, completed) = st.handle.events_after(st.cursor_seq);
            if !events.is_empty() {
                st.pending.extend(events);
                if let Some(ev) = st.pending.pop_front() {
                    st.cursor_seq = ev.seq;
                    if completed && st.pending.is_empty() {
                        st.done = true;
                    }
                    let frame = ev.format_sse_frame(&st.handle.stream_id).into_bytes();
                    return Some((Ok::<Vec<u8>, Infallible>(frame), st));
                }
            }
            if completed {
                return None;
            }
            tokio::select! {
                biased;
                changed = st.watch_rx.changed() => {
                    if changed.is_err() {
                        return None;
                    }
                }
                _ = st.ticker.tick() => {
                    return Some((Ok::<Vec<u8>, Infallible>(b": keep-alive\n\n".to_vec()), st));
                }
            }
        }
    });

    let mut http_response = (StatusCode::OK, Body::from_stream(stream)).into_response();
    let headers = http_response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    if let Some(session_id) = requested_session {
        if let Ok(value) = HeaderValue::from_str(session_id) {
            headers.insert(HeaderName::from_static(MCP_SESSION_HEADER), value);
        }
    }
    http_response
}

/// Upgrade an async JSON-RPC execution to a Streamable HTTP SSE response
/// (`Content-Type: text/event-stream`), buffering emitted events in
/// [`StreamableSseBuffer`] so mid-stream disconnects do not abort the running
/// tool call and clients can replay missed events via `Last-Event-ID`.
pub(super) fn streamable_rpc_sse_response<F>(
    buffer: Arc<StreamableSseBuffer>,
    active_sse_streams: Option<Arc<AtomicUsize>>,
    request_id: Option<Value>,
    requested_session: Option<&str>,
    keep_alive_interval: Duration,
    rpc_future: F,
) -> Response
where
    F: std::future::Future<Output = Option<String>> + Send + 'static,
{
    let stream_guard = match active_sse_streams {
        Some(counter) => match SseStreamGuard::acquire(counter, false) {
            Some(guard) => Some(guard),
            None => {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({ "error": "too many active SSE streams" })),
                )
                    .into_response();
            }
        },
        None => None,
    };
    let handle = buffer.create_stream(requested_session.map(str::to_string));
    let buffer_bg = Arc::clone(&buffer);
    let handle_bg = Arc::clone(&handle);
    tokio::spawn(async move {
        let body = match tokio::spawn(rpc_future).await {
            Ok(Some(body)) => Some(body),
            Ok(None) => None,
            Err(err) => {
                let err_resp =
                    JsonRpcResponse::err(request_id, -32603, format!("tool task failed: {err}"));
                serde_json::to_string(&err_resp).ok()
            }
        };
        if let Some(body) = body {
            buffer_bg.push_event(&handle_bg, "message", body);
        }
        buffer_bg.mark_completed(&handle_bg);
    });

    buffered_sse_stream_response(
        handle,
        0,
        true,
        requested_session,
        keep_alive_interval,
        stream_guard,
    )
}

/// Replay missed SSE events from [`StreamableSseBuffer`] for a `GET /mcp` or
/// `POST /mcp` request carrying `Last-Event-ID: <stream_id>:<seq>` and a
/// matching `Mcp-Session-Id`.
pub(super) fn replay_sse_response(
    state: &AppState,
    requested_session: Option<&str>,
    last_event_id: &str,
    keep_alive_interval: Duration,
) -> Response {
    let Some((stream_id, after_seq)) = parse_last_event_id(last_event_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid Last-Event-ID header" })),
        )
            .into_response();
    };
    let Some(handle) = state
        .streamable_sse_buffer
        .lookup_for_replay(stream_id, requested_session)
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "unknown or expired SSE stream" })),
        )
            .into_response();
    };
    let Some(stream_guard) = SseStreamGuard::acquire(Arc::clone(&state.active_sse_streams), false)
    else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "too many active SSE streams" })),
        )
            .into_response();
    };
    buffered_sse_stream_response(
        handle,
        after_seq,
        false,
        requested_session,
        keep_alive_interval,
        Some(stream_guard),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhm_core::policy::NodePolicy;

    #[tokio::test]
    async fn soft_reconnect_succeeds_at_stream_cap_while_net_new_is_rejected() {
        let state = AppState::new(NodePolicy::default(), None, true);
        let (id, _tx, _rx, _guard) = attach_sse(&state, None).expect("open session");
        state
            .active_sse_streams
            .store(MAX_ACTIVE_SSE_STREAMS, Ordering::Release);

        let reconnect = sse_response(&state, "/mcp", Some(id));
        assert_eq!(reconnect.status(), StatusCode::OK);

        let net_new = sse_response(&state, "/mcp", None);
        assert_eq!(net_new.status(), StatusCode::TOO_MANY_REQUESTS);
    }
}
