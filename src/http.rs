use std::{convert::Infallible, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response, sse::{Event, Sse}},
    routing::{get, post},
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{
    hub::{Hub, Seat},
    mcp::Tools,
    render,
    store::{Agent, Batch, Error, Store, now_ms, sha, slug},
};

/// How long a hook has to confirm it handed messages to Claude before they are offered again.
const HOOK_LEASE: Duration = Duration::from_secs(30);
/// A busy session gets messages from its hooks; after this long it is nudged anyway.
const BUSY_GRACE_MS: u64 = 90_000;
const RENOTIFY: Duration = Duration::from_secs(300);
const MAX_REPEATS: u32 = 2;
/// Claude Code ends a turn after 8 stop-hook continuations in a row and would discard that text.
const MAX_STOP_STREAK: u64 = 6;

#[derive(Clone)]
pub struct App {
    pub store: Store,
    pub hub: Arc<Hub>,
    /// Open streams per client address.
    pub addresses: Arc<Hub>,
    pub logins: Arc<crate::admin::Logins>,
    pub stop: CancellationToken,
}

pub fn router(app: App) -> Router {
    let tools = Tools { store: app.store.clone(), hub: app.hub.clone() };
    let mcp = StreamableHttpService::new(
        move || Ok(tools.clone()),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_max_request_body_bytes(256 * 1024)
            .with_cancellation_token(app.stop.child_token())
            // Tools need an unguessable session handle, so Host checks add nothing behind a proxy.
            .disable_allowed_hosts()
            .enforce_origin_validation(),
    );
    Router::new()
        .route("/v1/hook", post(hook))
        .route("/v1/ack", post(ack))
        .route("/v1/stream", get(stream))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .layer(middleware::from_fn_with_state(app.clone(), auth))
        // The second path forgives a server address entered with a trailing slash.
        .route_service("//mcp", mcp.clone())
        .route_service("/mcp", mcp)
        .route("/healthz", get(health))
        .merge(crate::admin::router(&app))
        .with_state(app)
}

async fn health(State(app): State<App>) -> Response {
    match tokio::time::timeout(Duration::from_secs(3), app.store.ping()).await {
        Ok(Ok(())) => (StatusCode::OK, "ok").into_response(),
        _ => (StatusCode::SERVICE_UNAVAILABLE, "redis unavailable").into_response(),
    }
}

fn bearer(h: &HeaderMap) -> Option<&str> {
    let v = h.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = v.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("bearer") && (10..200).contains(&token.trim().len())).then(|| token.trim())
}

/// The proxy appends the address it saw, so only the last entry can be trusted.
pub fn client_ip(h: &HeaderMap) -> String {
    let v = h.get_all("x-forwarded-for").iter().next_back().and_then(|v| v.to_str().ok()).unwrap_or("local");
    v.rsplit(',').next().unwrap_or("local").trim().to_string()
}

/// The address clients use: PUBLIC_URL, or else what this request was sent to.
pub fn base_url(configured: &str, h: &HeaderMap) -> String {
    if !configured.is_empty() {
        return configured.to_string();
    }
    let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).unwrap_or("");
    let host = get("host");
    if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(c)) {
        return "https://YOUR-SERVER".into();
    }
    format!("{}://{host}", if get("x-forwarded-proto") == "https" { "https" } else { "http" })
}

/// Who a plugin install is: the hash of a random key it made for itself. There is
/// nothing to sign up for; the key only proves two requests come from the same install.
#[derive(Clone)]
struct Install(String);

/// The person whose key came with the request; empty without one.
#[derive(Clone)]
struct Person(String);

async fn auth(State(app): State<App>, mut req: Request, next: Next) -> Response {
    let key = bearer(req.headers()).and_then(|t| t.strip_prefix("sb_"));
    match key.filter(|k| k.len() == 64 && k.chars().all(|c| c.is_ascii_hexdigit())) {
        Some(k) => {
            let id = sha(k)[..24].to_string();
            let person = match req.headers().get("x-switchboard-person").and_then(|v| v.to_str().ok()).map(str::trim) {
                None | Some("") => String::new(),
                // An unknown key becomes a person who does not exist, which `allowed` refuses.
                Some(k) => app.store.person_by_key(k).unwrap_or_else(|| "unknown".into()),
            };
            if let Err(e) = app.store.allowed(&person, &id) {
                return (StatusCode::FORBIDDEN, Json(json!({"error":e.to_string()}))).into_response();
            }
            req.extensions_mut().insert(Install(id));
            req.extensions_mut().insert(Person(person));
            next.run(req).await
        }
        None => (StatusCode::UNAUTHORIZED, Json(json!({"error":"missing or malformed install key"}))).into_response(),
    }
}

pub fn fail(e: Error) -> Response {
    match e {
        Error::User(m) => (StatusCode::BAD_REQUEST, Json(json!({ "error": m }))).into_response(),
        Error::Redis(r) => {
            tracing::error!(error = %r, "redis error");
            (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":"storage is temporarily unavailable"}))).into_response()
        }
    }
}

fn valid_sid(s: &str) -> bool {
    (8..=100).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

#[derive(Deserialize)]
struct Hook {
    event: String,
    session_id: String,
    #[serde(default)]
    previous: String,
    #[serde(default)]
    source: String,
    /// True when a person typed the prompt, false for wake-ups and other automatic turns.
    #[serde(default)]
    human: bool,
    #[serde(default)]
    repo: String,
    #[serde(default)]
    branch: String,
    #[serde(default)]
    folder: String,
    /// Name of the laptop or person, shown to others in the same rooms.
    #[serde(default)]
    label: String,
    /// Cursor of a check_inbox result the client has seen, which confirms that delivery.
    #[serde(default)]
    seen: u64,
}

async fn hook(State(app): State<App>, axum::Extension(Install(machine)): axum::Extension<Install>, axum::Extension(Person(person)): axum::Extension<Person>, headers: HeaderMap, Json(h): Json<Hook>) -> Response {
    // Runs to the end even if the client hangs up, so memory and Redis never disagree.
    let done = tokio::spawn(async move { handle_hook(&app, &machine, &person, &client_ip(&headers), h).await }).await;
    match done.unwrap_or_else(|_| Err(Error::User("internal error".into()))) {
        Ok(v) => Json(v).into_response(),
        Err(e) => fail(e),
    }
}

fn clip(s: &str, n: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(n).collect()
}

async fn handle_hook(app: &App, machine: &str, person: &str, ip: &str, h: Hook) -> Result<Value, Error> {
    let st = &app.store;
    if !valid_sid(&h.session_id) || !(h.previous.is_empty() || valid_sid(&h.previous)) {
        return crate::store::user("invalid session id");
    }
    // Sessions register on their first prompt, not at startup: Claude Code can
    // pre-start sessions nobody uses, and those would show up as ghosts.
    let create = h.event == "UserPromptSubmit";
    let project = if h.repo.is_empty() { &h.folder } else { h.repo.rsplit('/').next().unwrap_or("") };
    let base = [slug(&h.label), slug(project)].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("-");
    let base = if base.len() < 2 { "session".into() } else { base };
    let found = match st.register(machine, &h.session_id, &h.previous, &base, false).await? {
        None if create => {
            st.ip_limit("sessions", ip, st.cfg.sessions_per_ip_hour).await?;
            st.register(machine, &h.session_id, "", &base, true).await?
        }
        f => f,
    };
    let Some((me, created)) = found else {
        return Ok(json!({"context":"","ack":[]}));
    };
    if h.seen > 0 {
        st.ack(&me.id, h.seen, &[]).await?;
    }
    let mut f = vec![];
    if me.get("person") != person {
        f.push(("person", person.to_string()));
    }
    if create || h.event == "SessionStart" {
        for (k, v) in [("repo", &h.repo), ("branch", &h.branch)] {
            if !v.is_empty() {
                f.push((k, clip(v, 200)));
            }
        }
    }
    let empty = Batch::default();
    let mut intro = String::new();
    let batch = match h.event.as_str() {
        "SessionStart" => {
            st.memory.set_busy(&me.id, false);
            st.memory.set_streak(&me.id, 0);
            // Resume, clear and compact all lose the earlier introduction.
            intro = introduce(app, &me).await?;
            take(st, &me, 7000).await?
        }
        "UserPromptSubmit" => {
            st.memory.set_busy(&me.id, true);
            st.memory.set_streak(&me.id, 0);
            if h.human {
                st.human_input(&me.id).await?;
            }
            if created {
                intro = introduce(app, &me).await?;
            }
            take(st, &me, 7000).await?
        }
        "PostToolBatch" => {
            if !me.busy() || me.num("streak") > 0 {
                st.memory.set_busy(&me.id, true);
                st.memory.set_streak(&me.id, 0);
            }
            take(st, &me, 8500).await?
        }
        "Stop" => {
            let streak = me.num("streak");
            let b = if streak < MAX_STOP_STREAK { take(st, &me, 8500).await? } else { empty };
            if b.messages.is_empty() {
                st.memory.set_busy(&me.id, false);
                st.memory.set_streak(&me.id, 0);
            } else {
                st.memory.set_streak(&me.id, streak + 1);
            }
            b
        }
        "StopFailure" | "Interrupt" => {
            st.memory.set_busy(&me.id, false);
            empty
        }
        _ => empty,
    };
    st.set(&me.id, &f).await?;
    st.touch(&me).await?;
    // Re-evaluate wake-ups: a message may have landed while the session looked busy.
    let _ = st.changed.send(me.id.clone());
    let mut news = String::new();
    if create || h.event == "SessionStart" {
        for (room, n, lines) in st.board_news(&me.id).await? {
            news += &format!("Switchboard: {n} change{} in room {room} since this session last looked: {}.\n", if n == 1 { "" } else { "s" }, lines.join("; "));
        }
        news = news.chars().take(1500).collect();
    }
    let text = [intro, news, render::batch(&batch, batch.dropped)].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
    tracing::debug!(event = %h.event, source = %h.source, session = %me.name(), delivered = batch.messages.len(), "hook");
    Ok(json!({"session":me.id,"context":text,"ack":batch.messages.iter().map(|m| m.id).collect::<Vec<_>>()}))
}

async fn take(st: &Store, me: &Agent, chars: u64) -> Result<Batch, Error> {
    st.take(&me.id, HOOK_LEASE, 20, chars).await
}

async fn introduce(app: &App, me: &Agent) -> Result<String, Error> {
    let (mut rooms, mut shared) = (vec![], String::new());
    for r in app.store.my_rooms(&me.id).await? {
        if shared.len() < 1200 {
            shared += &format!(" {}", crate::board::brief(&app.store, me, &r).await?);
        }
        rooms.push(r.name);
    }
    let shared = shared.trim_end();
    let rooms = if rooms.is_empty() { "none yet".to_string() } else { rooms.into_iter().take(20).collect::<Vec<_>>().join(", ") };
    Ok(format!(
        "Switchboard can connect this session with Claude sessions on other machines through private rooms. This session is \"{}\" and its handle is {} \
         (the `session` argument of every Switchboard tool). Rooms joined: {rooms}.{shared} Rooms also share context, scratchpads and todos; room_overview shows them. Messages from other sessions arrive on their own, right away. rename_session changes this session's name. \
         create_room makes a private room and returns a token for the user to share; join_room takes such a token. The handle is private to this session.",
        me.name(), me.id
    ))
}

#[derive(Deserialize)]
struct Ack {
    session_id: String,
    ids: Vec<u64>,
}

async fn ack(State(app): State<App>, axum::Extension(Install(machine)): axum::Extension<Install>, Json(a): Json<Ack>) -> Response {
    let run = async {
        if !valid_sid(&a.session_id) || a.ids.len() > 100 {
            return crate::store::user("invalid acknowledgement");
        }
        match app.store.register(&machine, &a.session_id, "", "x", false).await? {
            Some((me, _)) => app.store.ack(&me.id, 0, &a.ids).await,
            None => Ok(0),
        }
    };
    match run.await {
        Ok(n) => Json(json!({ "acknowledged": n })).into_response(),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
struct StreamArgs {
    session_id: String,
}

struct Live {
    app: App,
    machine: String,
    sid: String,
    seat: Seat,
    _address: Seat,
    rx: tokio::sync::broadcast::Receiver<String>,
    notified: u64,
    at: Instant,
    repeats: u32,
    first: bool,
}

/// Outbound-only push: the laptop opens this stream, so nothing has to reach into its network.
async fn stream(
    State(app): State<App>, axum::Extension(Install(machine)): axum::Extension<Install>,
    Query(q): Query<StreamArgs>, headers: HeaderMap,
) -> Response {
    if !valid_sid(&q.session_id) {
        return fail(Error::User("invalid session id".into()));
    }
    let ip = client_ip(&headers);
    if app.addresses.count(&ip) >= app.store.cfg.streams_per_ip {
        return (StatusCode::TOO_MANY_REQUESTS, "too many open connections from this network").into_response();
    }
    let mut address = Seat { hub: app.addresses.clone(), id: None };
    address.sit(&ip);
    // After a reconnect the client says what it already announced, so it is not announced twice.
    let notified = headers.get("last-event-id").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).unwrap_or(0);
    let live = Live {
        seat: Seat { hub: app.hub.clone(), id: None },
        rx: app.store.changed.subscribe(),
        _address: address,
        sid: q.session_id,
        machine, app, notified,
        at: Instant::now(),
        repeats: 0,
        first: true,
    };
    let events = futures_util::stream::unfold(live, |mut l| async move {
        let e = l.next().await?;
        Some((Ok::<_, Infallible>(e), l))
    });
    ([("x-accel-buffering", "no")], Sse::new(events)).into_response()
}

impl Live {
    /// The next event, or None to end the stream (shutdown).
    async fn next(&mut self) -> Option<Event> {
        if std::mem::take(&mut self.first) {
            return Some(Event::default().comment("connected"));
        }
        loop {
            match self.wake().await {
                Ok(Some(e)) => return Some(e),
                Ok(None) => {}
                // No longer welcome here. The next connection attempt is told why.
                Err(Error::User(_)) => return None,
                Err(e) => tracing::warn!(error = %e, "wake check failed"),
            }
            let tick = tokio::time::sleep(Duration::from_secs(15));
            tokio::pin!(tick);
            loop {
                tokio::select! {
                    _ = self.app.stop.cancelled() => return None,
                    _ = &mut tick => return Some(Event::default().comment("ping")),
                    r = self.rx.recv() => match r {
                        // Before registration this session has no id to match, so check on any change.
                        Ok(id) if self.seat.id.as_ref().is_none_or(|me| *me == id) => break,
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => break,
                        Err(_) => return None,
                    }
                }
            }
        }
    }

    async fn wake(&mut self) -> Result<Option<Event>, Error> {
        let st = &self.app.store;
        let Some((me, _)) = st.register(&self.machine, &self.sid, "", "x", false).await? else { return Ok(None) };
        st.allowed(me.get("person"), &self.machine)?;
        self.seat.sit(&me.id);
        let p = st.pending(&me.id).await?;
        let Some(first) = p.first else { return Ok(None) };
        if me.busy() && now_ms().saturating_sub(first.at) < BUSY_GRACE_MS {
            return Ok(None);
        }
        let fresh = p.newest > self.notified;
        if !fresh && (self.repeats >= MAX_REPEATS || self.at.elapsed() < RENOTIFY) {
            return Ok(None);
        }
        self.repeats = if fresh { 0 } else { self.repeats + 1 };
        self.notified = p.newest;
        self.at = Instant::now();
        // `urgent` is what plugins before 0.5 read. Metadata only: the text itself is delivered, wrapped and labelled, by the prompt hook.
        let place = first.room.map(|r| format!(" in room {r}")).unwrap_or_default();
        let data = json!({"waiting":p.waiting,"urgent":p.waiting,"from":first.from,"place":place});
        Ok(Some(Event::default().event("wake").id(p.newest.to_string()).data(data.to_string())))
    }
}
