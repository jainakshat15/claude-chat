//! The admin dashboard: one page built into the server, off until ADMIN_PASSWORD is set.
//!
//! Live events come from this process, never from Redis. Redis is read when the page
//! opens and when something is looked at. Session handles are credentials, so the page
//! only ever sees a hash of them.

use std::{collections::{BTreeMap, HashMap}, convert::Infallible, sync::Mutex, time::Duration};

use axum::{
    Json, Router,
    extract::{Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response, sse::{Event, Sse}},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use crate::{
    http::{App, client_ip, fail},
    store::{Agent, Delivered, Error, Result, Store, now_ms, random_id, sha, user},
};

const LOGIN_MS: u64 = 12 * 3_600_000;
const TRIES: u32 = 8;
const TRIES_MS: u64 = 15 * 60_000;
const COOKIE: &str = "switchboard_admin";

/// Logins live in memory, so a restart signs everyone out.
#[derive(Default)]
pub struct Logins(Mutex<(HashMap<String, u64>, HashMap<String, (u32, u64)>)>);

impl Logins {
    fn lock(&self) -> std::sync::MutexGuard<'_, (HashMap<String, u64>, HashMap<String, (u32, u64)>)> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn valid(&self, h: &HeaderMap) -> bool {
        cookie(h).is_some_and(|c| self.lock().0.get(&sha(c)).is_some_and(|end| *end > now_ms()))
    }
    /// Counts a try before the password is looked at, so parallel guesses are limited too.
    fn may_try(&self, ip: &str) -> bool {
        let now = now_ms();
        let mut s = self.lock();
        s.1.retain(|_, (_, end)| *end > now);
        let t = s.1.entry(ip.into()).or_insert((0, now + TRIES_MS));
        t.0 += 1;
        t.0 <= TRIES
    }
}

fn cookie(h: &HeaderMap) -> Option<&str> {
    h.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

pub fn router(app: &App) -> Router<App> {
    if app.store.cfg.admin_password.is_empty() {
        let off = || async { (StatusCode::NOT_FOUND, "The dashboard is off. Set ADMIN_PASSWORD on the server to turn it on.") };
        return Router::new().route("/admin", get(off));
    }
    let api = Router::new()
        .route("/admin/api/state", get(state))
        .route("/admin/api/room", get(room))
        .route("/admin/api/direct", get(direct))
        .route("/admin/api/events", get(events))
        .route("/admin/api/action", post(action))
        .route("/admin/api/logout", post(logout))
        .layer(middleware::from_fn_with_state(app.clone(), signed_in));
    let file = |kind: &'static str, body: &'static str| get(move || async move { ([(header::CONTENT_TYPE, kind)], body) });
    Router::new()
        .route("/admin", file("text/html; charset=utf-8", include_str!("ui/admin.html")))
        .route("/admin/app.js", file("text/javascript; charset=utf-8", include_str!("ui/admin.js")))
        .route("/admin/app.css", file("text/css; charset=utf-8", include_str!("ui/admin.css")))
        .route("/admin/api/login", post(login))
        .merge(api)
        .layer(middleware::from_fn(guard))
}

/// Applies to every answer: nothing cached, nothing loaded from elsewhere, no framing.
/// Writes need a header that other websites cannot send.
async fn guard(req: Request, next: Next) -> Response {
    if req.method() == "POST" && !req.headers().contains_key("x-switchboard-admin") {
        return (StatusCode::FORBIDDEN, "missing header").into_response();
    }
    let mut r = next.run(req).await;
    for (k, v) in [
        ("cache-control", "no-store"), ("x-content-type-options", "nosniff"), ("referrer-policy", "no-referrer"), ("x-frame-options", "DENY"),
        ("content-security-policy", "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src data:; form-action 'none'; base-uri 'none'; frame-ancestors 'none'"),
    ] {
        r.headers_mut().insert(k, http::HeaderValue::from_static(v));
    }
    r
}

async fn signed_in(State(app): State<App>, req: Request, next: Next) -> Response {
    if app.logins.valid(req.headers()) { next.run(req).await } else { (StatusCode::UNAUTHORIZED, Json(json!({"error":"Sign in first"}))).into_response() }
}

#[derive(Deserialize)]
struct Login { user: String, password: String }

async fn login(State(app): State<App>, h: HeaderMap, Json(l): Json<Login>) -> Response {
    let ip = client_ip(&h);
    if !app.logins.may_try(&ip) {
        return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error":"Too many tries. Wait 15 minutes"}))).into_response();
    }
    let c = &app.store.cfg;
    // Comparing hashes reveals nothing about how much of the password was right.
    if sha(&format!("{}\n{}", l.user.trim(), l.password)) != sha(&format!("{}\n{}", c.admin_user, c.admin_password)) {
        tracing::warn!(%ip, "failed dashboard sign-in");
        return (StatusCode::UNAUTHORIZED, Json(json!({"error":"Wrong ID or password"}))).into_response();
    }
    let token = random_id(32);
    {
        let mut s = app.logins.lock();
        let now = now_ms();
        s.0.retain(|_, end| *end > now);
        s.0.insert(sha(&token), now + LOGIN_MS);
        s.1.remove(&ip);
    }
    let secure = if h.get("x-forwarded-proto").is_some_and(|v| v == "https") { "; Secure" } else { "" };
    ([(header::SET_COOKIE, format!("{COOKIE}={token}; Path=/admin; HttpOnly; SameSite=Strict; Max-Age={}{secure}", LOGIN_MS / 1000))], Json(json!({"ok":true}))).into_response()
}

async fn logout(State(app): State<App>, h: HeaderMap) -> Response {
    if let Some(c) = cookie(&h) { app.logins.lock().0.remove(&sha(c)); }
    ([(header::SET_COOKIE, format!("{COOKIE}=; Path=/admin; Max-Age=0"))], Json(json!({"ok":true}))).into_response()
}

fn answer(r: Result<Value>) -> Response {
    match r { Ok(v) => Json(v).into_response(), Err(e) => fail(e) }
}

/// What the page calls a session. The handle itself would let the reader act as it.
pub fn public_id(id: &str) -> String {
    sha(id)[..12].to_string()
}

pub fn message(st: &Store, id: u64, m: &crate::store::Message) -> Value {
    json!({"id":id,"from":m.from,"room":m.room,"to":m.to,"reply_to":m.reply_to,"at":m.at,
        "body":if st.cfg.admin_sees_messages { m.body.as_str() } else { "" }})
}
fn messages(st: &Store, ms: &[Delivered]) -> Vec<Value> {
    ms.iter().map(|d| message(st, d.id, &d.msg)).collect()
}

fn presence(app: &App, id: &str) -> &'static str {
    if !app.hub.connected(id) { "off" } else if app.store.memory.activity(id).0 { "busy" } else { "idle" }
}

async fn state(State(app): State<App>) -> Response {
    answer(async {
        let st = &app.store;
        let ids = st.all_agents(500).await?;
        let mut sessions = vec![];
        for (a, seen) in &ids {
            let mut v = json!({"id":public_id(&a.id),"name":a.name(),"presence":presence(&app, &a.id),"seen":seen,"created":a.num("created"),
                "person":st.person_name(a.get("person")),"person_id":a.get("person"),"install":a.get("machine")});
            for k in ["repo", "branch", "status", "working_on", "blockers"] {
                if !a.get(k).is_empty() { v[k] = json!(a.get(k)) }
            }
            if let Ok(f) = serde_json::from_str::<Vec<String>>(a.get("files")) { v["files"] = json!(f) }
            sessions.push(v);
        }
        let (rooms, recent) = st.all_rooms(300, 20, 25).await?;
        let rooms: Vec<_> = rooms.iter().map(|(r, at)| json!({"name":r.name,"topic":r.get("topic"),"paused":r.get("paused")=="1","created":r.num("created"),"active":at,
            "owner":public_id(r.get("owner")),"members":r.members.iter().map(|m| public_id(m)).collect::<Vec<_>>()})).collect();
        Ok(json!({"version":env!("CARGO_PKG_VERSION"),"now":now_ms(),"invite_only":st.cfg.invite_only,"text":st.cfg.admin_sees_messages,"retention_days":st.cfg.retention_days,
            "sessions":sessions,"rooms":rooms,"people":st.people_list(),"blocked":st.blocked_installs(),"recent":messages(st, &recent)}))
    }.await)
}

#[derive(Deserialize)]
struct RoomArgs { name: String, #[serde(default)] before: u64 }

async fn room(State(app): State<App>, Query(q): Query<RoomArgs>) -> Response {
    answer(async {
        let st = &app.store;
        let Some(r) = st.room(&q.name).await? else { return user("that room no longer exists") };
        let ms = st.history(&Store::room_log(&r.name), q.before, 60).await?;
        let mut v = json!({"messages":messages(st, &ms),"more":ms.len() == 60});
        if q.before == 0 {
            let b = crate::board::admin_view(st, &r).await?;
            for k in ["context", "pads", "todos"] { v[k] = b[k].clone() }
        }
        Ok(v)
    }.await)
}

#[derive(Deserialize)]
struct DirectArgs { session: String }

/// Messages between this session and each session it shares a room with.
async fn direct(State(app): State<App>, Query(q): Query<DirectArgs>) -> Response {
    answer(async {
        let st = &app.store;
        let me = find(st, &q.session).await?;
        let others: Vec<String> = st.roommates(&me.id).await?.into_iter().map(|a| a.id).filter(|i| *i != me.id).collect();
        Ok(json!({"messages":messages(st, &st.direct_messages(&me.id, &others, 40).await?)}))
    }.await)
}

async fn find(st: &Store, public: &str) -> Result<Agent> {
    match st.agent_ids().await?.into_iter().find(|i| public_id(i) == public) {
        Some(id) => st.by_handle(&id).await,
        None => user("that session no longer exists"),
    }
}

#[derive(Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
enum Action {
    ShowToken { room: String },
    ReplaceToken { room: String },
    PauseRoom { room: String, on: bool },
    DeleteRoom { room: String },
    RemoveMember { room: String, session: String },
    DeleteSession { session: String },
    AddPerson { name: String },
    NewKey { person: String },
    BlockPerson { person: String, on: bool },
    DeletePerson { person: String },
    BlockInstall { install: String, on: bool },
}

async fn action(State(app): State<App>, Json(a): Json<Action>) -> Response {
    // Runs to the end even if the page is closed, so memory and Redis never disagree.
    let done = tokio::spawn(async move { act(&app, a).await }).await;
    answer(done.unwrap_or_else(|_| Err(Error::User("internal error".into()))))
}

async fn act(app: &App, a: Action) -> Result<Value> {
    let st = &app.store;
    let need = async |name: &str| match st.room(name).await? { Some(r) => Ok(r), None => user("that room no longer exists") };
    let mut out = json!({"ok":true});
    let mut access = false;
    match a {
        Action::ShowToken { room } => out["token"] = json!(need(&room).await?.token()),
        Action::ReplaceToken { room } => { need(&room).await?; out["token"] = json!(st.rotate_room(&room).await?) }
        Action::PauseRoom { room, on } => { need(&room).await?; st.set_room(&room, &[("paused", (on as u8).to_string())]).await? }
        Action::DeleteRoom { room } => st.delete_room(&need(&room).await?).await?,
        Action::RemoveMember { room, session } => {
            let (r, s) = (need(&room).await?, find(st, &session).await?);
            // New token first: if the second step fails, the member can be removed again.
            st.rotate_room(&r.name).await?;
            st.leave_room(&s.id, &r.name).await?;
        }
        Action::DeleteSession { session } => st.delete_agent(&find(st, &session).await?).await?,
        Action::AddPerson { name } => out["key"] = json!(st.new_key(None, &name).await?),
        Action::NewKey { person } => out["key"] = json!(st.new_key(Some(&person), "").await?),
        Action::BlockPerson { person, on } => { st.block_person(&person, on).await?; access = true }
        Action::DeletePerson { person } => { st.delete_person(&person).await?; access = true }
        Action::BlockInstall { install, on } => { st.block_install(&install, on).await?; access = true }
    }
    if access {
        // Every open connection checks again whether it is still welcome.
        for id in app.hub.ids() { let _ = st.changed.send(id); }
    }
    st.emit(|| json!({"t":"changed"}));
    Ok(out)
}

struct Feed {
    app: App,
    headers: HeaderMap,
    rx: tokio::sync::broadcast::Receiver<std::sync::Arc<str>>,
    shown: BTreeMap<String, &'static str>,
    tick: tokio::time::Interval,
    ticks: u32,
}

async fn events(State(app): State<App>, headers: HeaderMap) -> Response {
    let feed = Feed { rx: app.store.events.subscribe(), app, headers, shown: BTreeMap::new(), tick: tokio::time::interval(Duration::from_secs(1)), ticks: 0 };
    let s = futures_util::stream::unfold(feed, |mut f| async move {
        let e = f.next().await?;
        Some((Ok::<_, Infallible>(e), f))
    });
    ([("x-accel-buffering", "no")], Sse::new(s)).into_response()
}

impl Feed {
    async fn next(&mut self) -> Option<Event> {
        loop {
            tokio::select! {
                _ = self.app.stop.cancelled() => return None,
                e = self.rx.recv() => return match e {
                    Ok(e) => Some(Event::default().data(&*e)),
                    Err(RecvError::Lagged(_)) => Some(Event::default().data(r#"{"t":"changed"}"#)),
                    Err(RecvError::Closed) => None,
                },
                _ = self.tick.tick() => {
                    if !self.app.logins.valid(&self.headers) { return None }
                    // Who is connected and working is known here, so differences are all that is sent.
                    let now: BTreeMap<_, _> = self.app.hub.ids().iter().map(|i| (public_id(i), presence(&self.app, i))).collect();
                    let mut diff: BTreeMap<_, _> = now.iter().filter(|(k, v)| self.shown.get(*k) != Some(v)).map(|(k, v)| (k.clone(), *v)).collect();
                    diff.extend(self.shown.keys().filter(|k| !now.contains_key(*k)).map(|k| (k.clone(), "off")));
                    self.shown = now;
                    self.ticks += 1;
                    if !diff.is_empty() || self.ticks == 1 { return Some(Event::default().data(json!({"t":"presence","set":diff}).to_string())) }
                    if self.ticks % 15 == 0 { return Some(Event::default().comment("ping")) }
                }
            }
        }
    }
}
