use std::{collections::HashMap, sync::Arc, time::Duration};

use redis::{AsyncCommands, FromRedisValue, Script, aio::ConnectionManager, aio::ConnectionManagerConfig};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;

use serde_json::json;

use crate::{admin::public_id, config::Config, lua, memory::Memory};

/// Errors a caller can act on, versus infrastructure failures they cannot.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    User(String),
    #[error("storage is temporarily unavailable; nothing was confirmed, so retry in a few seconds")]
    Redis(#[from] redis::RedisError),
}
pub type Result<T> = std::result::Result<T, Error>;
pub fn user<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::User(msg.into()))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    /// Random; keeps otherwise identical messages distinct inside a sorted set.
    pub uid: String,
    pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<u64>,
    pub at: u64,
}

#[derive(Clone, Debug)]
pub struct Delivered {
    pub id: u64,
    pub msg: Message,
    pub redelivered: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Batch {
    pub messages: Vec<Delivered>,
    pub waiting: u64,
    /// Older messages lost to a full inbox since the last delivery.
    pub dropped: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Agent {
    pub id: String,
    pub f: HashMap<String, String>,
}
impl Agent {
    pub fn get(&self, k: &str) -> &str {
        self.f.get(k).map(String::as_str).unwrap_or("")
    }
    pub fn name(&self) -> &str {
        self.get("name")
    }
    pub fn busy(&self) -> bool {
        self.get("busy") == "1"
    }
    pub fn num(&self, k: &str) -> u64 {
        self.get(k).parse().unwrap_or(0)
    }
}

#[derive(Clone, Debug)]
pub struct Pending {
    pub waiting: u64,
    pub newest: u64,
    pub first: Option<Message>,
    /// When an unconfirmed delivery runs out and counts as waiting again (ms).
    pub retry_at: Option<u64>,
}
impl Pending {
    /// The first four values every inbox script answers with.
    fn read(r: &[String]) -> Self {
        Self {
            waiting: r[0].parse().unwrap_or(0),
            newest: r[1].parse().unwrap_or(0),
            first: serde_json::from_str(&r[2]).ok(),
            retry_at: r[3].parse().ok().filter(|t| *t > 0),
        }
    }
}

pub enum Dest {
    /// Everyone in the room.
    Room(String),
    /// Only these session ids.
    Agents(Vec<String>),
}

pub struct Sent {
    pub id: u64,
    pub duplicate: bool,
    pub recipients: Vec<String>,
}

pub struct Room {
    pub name: String,
    pub f: HashMap<String, String>,
    pub members: Vec<String>,
}
impl Room {
    pub fn get(&self, k: &str) -> &str {
        self.f.get(k).map(String::as_str).unwrap_or("")
    }
    pub fn num(&self, k: &str) -> u64 {
        self.get(k).parse().unwrap_or(0)
    }
    pub fn token(&self) -> String {
        room_token(&self.name, self.get("secret"))
    }
}

#[derive(Clone)]
pub struct Store {
    con: ConnectionManager,
    pub memory: Arc<Memory>,
    pub cfg: Config,
    pub people: Arc<std::sync::RwLock<crate::people::People>>,
    /// What the dashboard shows live.
    pub events: broadcast::Sender<Arc<str>>,
    /// Announces agent ids whose inbox or state changed, to wake live streams.
    pub changed: broadcast::Sender<String>,
}

/// After this long without a command the connection is checked before it is used.
const QUIET: Duration = Duration::from_secs(10);

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn random_id(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    getrandom::fill(&mut b).expect("the operating system must provide randomness");
    hex(&b)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn sha(s: &str) -> String {
    hex(&Sha256::digest(s.as_bytes()))
}

/// Names travel in Redis keys, XML-like attributes and prompts, so they are restricted.
pub fn slug(input: &str) -> String {
    let mut s = String::new();
    for c in input.trim().trim_start_matches(['#', '@']).to_lowercase().chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            s.push(c)
        } else if !s.ends_with('-') && !s.is_empty() {
            s.push('-')
        }
        if s.len() >= 40 {
            break;
        }
    }
    s.trim_end_matches('-').to_string()
}

pub fn valid_name(what: &str, input: &str) -> Result<String> {
    let s = slug(input);
    if s.len() < 2 {
        return user(format!("{what} must contain at least 2 letters or digits (a-z, 0-9, - and _)"));
    }
    Ok(s)
}

impl Store {
    pub async fn connect(cfg: Config) -> anyhow::Result<Self> {
        // Never print the address itself: it can contain a password.
        let invalid = |_| anyhow::anyhow!("REDIS_URL is not a valid redis:// or rediss:// address");
        let client = if cfg.redis_ca_file.is_empty() {
            redis::Client::open(cfg.redis_url.as_str()).map_err(invalid)?
        } else {
            let ca = std::fs::read(&cfg.redis_ca_file).map_err(|e| anyhow::anyhow!("cannot read REDIS_CA_FILE: {e}"))?;
            let certs = redis::TlsCertificates { client_tls: None, root_cert: Some(ca) };
            redis::Client::build_with_tls(cfg.redis_url.as_str(), certs)
                .map_err(|e| anyhow::anyhow!("REDIS_CA_FILE needs a rediss:// REDIS_URL and a valid PEM file: {e}"))?
        };
        let mc = ConnectionManagerConfig::new()
            .set_connection_timeout(Some(Duration::from_secs(3)))
            .set_response_timeout(Some(Duration::from_secs(5)))
            .set_max_delay(Duration::from_secs(2))
            .set_number_of_retries(5);
        let address = client.get_connection_info().addr().to_string();
        tracing::info!(%address, "connecting to Redis");
        let tls = cfg.redis_url.starts_with("rediss:");
        let con = ConnectionManager::new_with_config(client, mc).await.map_err(|e| {
            let hint = if tls { ". If its certificate comes from a private authority, set REDIS_CA_FILE" } else { "" };
            anyhow::anyhow!("no usable connection to {address}: {e}{hint}")
        })?;
        // Scripts touch several keys at once, which a cluster cannot do. Some hosted
        // servers do not allow INFO; then the first script reports the problem instead.
        let info: String = redis::cmd("INFO").query_async(&mut con.clone()).await.unwrap_or_default();
        anyhow::ensure!(!info.contains("cluster_enabled:1"), "Redis Cluster is not supported; use a single Redis server");
        if info.lines().any(|l| l.starts_with("maxmemory_policy:") && !l.contains("noeviction")) {
            tracing::warn!("Redis may evict keys when memory is full, which would lose messages; set maxmemory-policy to noeviction");
        }
        Ok(Self { con, memory: Arc::default(), cfg, changed: broadcast::channel(256).0, people: Arc::default(), events: broadcast::channel(1024).0 })
    }

    /// Tells open dashboards. Costs nothing while none is open.
    pub fn emit(&self, f: impl FnOnce() -> serde_json::Value) {
        if self.events.receiver_count() > 0 {
            let _ = self.events.send(f().to_string().into());
        }
    }

    /// The connection to use for one command. Redis servers and networks close idle
    /// connections, which only shows when the next command fails. So after a quiet
    /// spell a PING goes first and takes that failure, and reconnects if needed.
    pub async fn con(&self) -> ConnectionManager {
        if self.memory.quiet_for() >= QUIET {
            for wait in [0, 50, 200, 500, 1000] {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                let ping = redis::cmd("PING").query_async::<String>(&mut self.con.clone()).await;
                match ping {
                    Ok(_) => break,
                    Err(e) => {
                        tracing::info!(error = %e, "idle Redis connection was closed; reconnecting");
                        self.memory.doubt();
                    }
                }
            }
        }
        self.memory.used();
        self.con.clone()
    }

    async fn run<T: FromRedisValue>(&self, script: &str, args: &[String]) -> Result<T> {
        let s = Script::new(script);
        let mut inv = s.prepare_invoke();
        for a in args {
            inv.arg(a);
        }
        match inv.invoke_async(&mut self.con().await).await {
            Ok(v) => Ok(v),
            Err(e) => {
                self.memory.doubt();
                Err(e.into())
            }
        }
    }

    pub async fn ping(&self) -> Result<()> {
        // Asked often by health checks. A failed script clears this at once.
        if self.memory.redis_ok(Duration::from_secs(300)) {
            return Ok(());
        }
        let _: String = redis::cmd("PING").query_async(&mut self.con().await).await?;
        self.memory.set_redis_ok();
        Ok(())
    }

    /// Counts one action against an address; refuses once the hourly limit is reached.
    pub async fn ip_limit(&self, what: &str, ip: &str, max: u64) -> Result<()> {
        let key = format!("sb:ip:{what}:{}:{}", &sha(ip)[..16], now_ms() / 3_600_000);
        let (n,): (u64,) = redis::pipe().atomic().incr(&key, 1).expire(&key, 7200).ignore().query_async(&mut self.con().await).await?;
        if n > max {
            return user(format!("too many new {what} from this network in the last hour; try again later"));
        }
        Ok(())
    }

    // ---- sessions -----------------------------------------------------------

    /// Finds the agent behind a Claude session, creating it when `create` is set.
    /// `prev` carries the identity over when /clear gives a session a new id.
    pub async fn register(
        &self, machine: &str, sid: &str, prev: &str, base: &str, create: bool,
    ) -> Result<Option<(Agent, bool)>> {
        let key = |sid: &str| format!("{machine}:{sid}");
        if prev.is_empty() || prev == sid {
            match self.memory.id(&key(sid)) {
                Some(Some(id)) => match self.agent(&id).await? {
                    Some(a) => return Ok(Some((a, false))),
                    None => self.memory.forget_ids(&[&key(sid)]),
                },
                Some(None) if !create => return Ok(None),
                _ => {}
            }
        }
        let version = self.memory.ids_version();
        let base = { let s = slug(base); if s.len() < 2 { slug(machine) } else { s } };
        let r: Vec<String> = self
            .run(lua::REGISTER, &[
                machine.into(), sid.into(), prev.into(), base, format!("a_{}", random_id(16)),
                now_ms().to_string(), self.cfg.ttl().to_string(), (create as u8).to_string(),
            ])
            .await?;
        match r[1].as_str() {
            "absent" => {
                self.memory.learn_id(&key(sid), None, version);
                return Ok(None);
            }
            "existing" => self.memory.learn_id(&key(sid), Some(r[0].clone()), version),
            _ => {
                self.memory.forget_ids(&[&key(sid), &key(prev)]);
                self.memory.forget_fields(&r[0]);
            }
        }
        let agent = self.agent(&r[0]).await?.ok_or_else(|| Error::User("session expired; retry".into()))?;
        if r[1] == "created" {
            self.emit(|| json!({"t":"changed","what":"connected for the first time","by":agent.name()}));
        }
        Ok(Some((agent, r[1] == "created")))
    }

    pub async fn agent(&self, id: &str) -> Result<Option<Agent>> {
        let mut f = match self.memory.fields(id) {
            Some(f) => f,
            None => {
                let version = self.memory.fields_version(id);
                let f: HashMap<String, String> = self.con().await.hgetall(format!("sb:agent:{id}")).await?;
                if f.is_empty() {
                    return Ok(None);
                }
                self.memory.learn_fields(id, &f, version);
                f
            }
        };
        let (busy, streak) = self.memory.activity(id);
        f.insert("busy".into(), (busy as u8).to_string());
        f.insert("streak".into(), streak.to_string());
        Ok(Some(Agent { id: id.into(), f }))
    }

    /// The handle is 128 random bits and only ever shown to its own session, so holding it is the proof.
    pub async fn by_handle(&self, id: &str) -> Result<Agent> {
        let ok = id.len() == 34 && id.starts_with("a_");
        match if ok { self.agent(id).await? } else { None } {
            Some(a) => Ok(a),
            None => user("unknown session handle. Use the handle Switchboard gave this session, or call `register` to get one"),
        }
    }

    /// Saves only what differs from what is stored already.
    pub async fn set(&self, id: &str, fields: &[(&str, String)]) -> Result<()> {
        let known = self.memory.fields(id).unwrap_or_default();
        let new: Vec<_> = fields.iter().filter(|(k, v)| known.get(*k) != Some(v)).cloned().collect();
        if new.is_empty() {
            return Ok(());
        }
        let r: std::result::Result<(), _> = self.con().await.hset_multiple(format!("sb:agent:{id}"), &new).await;
        self.memory.forget_fields(id);
        Ok(r?)
    }

    /// Notes that a session is active. Redis hears of it once an hour, which is plenty
    /// for expiry times counted in days.
    pub async fn touch(&self, a: &Agent) -> Result<()> {
        let now = now_ms();
        if !self.memory.seen(&a.id, now) {
            return Ok(());
        }
        let ttl = self.cfg.ttl() as i64;
        let mut p = redis::pipe();
        p.zadd("sb:agents", &a.id, now).ignore();
        for k in [
            format!("sb:agent:{}", a.id), format!("sb:session:{}:{}", a.get("machine"), a.get("sid")),
            format!("sb:name:{}", a.name()), format!("sb:member_of:{}", a.id),
        ] {
            p.expire(k, ttl).ignore();
        }
        let _: () = p.query_async(&mut self.con().await).await?;
        self.memory.saved(&a.id, now);
        Ok(())
    }

    pub async fn rename(&self, id: &str, name: &str) -> Result<bool> {
        let done = self.run::<i64>(lua::RENAME, &[id.into(), name.into(), self.cfg.ttl().to_string()]).await? == 1;
        self.memory.forget_fields(id);
        if done { self.emit(|| json!({"t":"changed","what":format!("is now called {name}"),"by_id":public_id(id)})) }
        Ok(done)
    }

    /// Every session sharing a room with this one, itself included. Nobody else is visible.
    pub async fn roommates(&self, id: &str) -> Result<Vec<Agent>> {
        let mut ids = std::collections::BTreeSet::from([id.to_string()]);
        for r in self.my_rooms(id).await? {
            ids.extend(r.members);
        }
        let mut out = vec![];
        for id in ids {
            if let Some(a) = self.agent(&id).await? {
                out.push(a);
            }
        }
        Ok(out)
    }

    pub async fn last_seen(&self, id: &str) -> Result<u64> {
        if let Some(at) = self.memory.last_seen(id) {
            return Ok(at);
        }
        let at = self.con().await.zscore::<_, _, Option<f64>>("sb:agents", id).await?.unwrap_or(0.0) as u64;
        self.memory.learn_last_seen(id, at);
        Ok(at)
    }

    /// Finds a session by name among those sharing a room with `me`.
    pub async fn roommate(&self, me: &str, name: &str) -> Result<Agent> {
        let want = slug(name);
        let all = self.roommates(me).await?;
        if let Some(a) = all.iter().find(|a| a.name() == want) {
            return Ok(a.clone());
        }
        let others: Vec<_> = all.iter().filter(|a| a.id != me).map(Agent::name).take(20).collect();
        user(format!("no session named {want:?} shares a room with this one. Reachable now: {}",
            if others.is_empty() { "nobody yet".into() } else { others.join(", ") }))
    }

    pub async fn names(&self, ids: &[String]) -> Result<HashMap<String, String>> {
        let mut out = HashMap::new();
        for id in ids {
            if let Some(a) = self.agent(id).await? {
                out.insert(id.clone(), a.name().to_string());
            }
        }
        Ok(out)
    }

    /// A person typed something, so automatic replies are allowed again.
    pub async fn human_input(&self, id: &str) -> Result<()> {
        if !self.memory.guard_clear(id) {
            let _: () = self.con().await.del(format!("sb:auto:{id}")).await?;
            self.memory.set_guard_clear(id, true);
        }
        Ok(())
    }

    // ---- rooms --------------------------------------------------------------

    /// Creates a private room. The name gets a short suffix, so any name is available
    /// and nobody learns which rooms exist. Returns the room name and its token.
    pub async fn create_room(&self, owner: &str, name: &str, topic: &str) -> Result<(String, String)> {
        for _ in 0..5 {
            let room = format!("{}-{}", name.chars().take(32).collect::<String>().trim_end_matches('-'), random_id(2));
            let secret = random_id(16);
            let r: String = self
                .run(lua::CREATE_ROOM, &[
                    room.clone(), owner.into(), topic.into(), secret.clone(), now_ms().to_string(),
                    self.cfg.ttl().to_string(), self.cfg.max_rooms.to_string(),
                ])
                .await?;
            match r.as_str() {
                "ok" => {
                    self.emit(|| json!({"t":"changed","what":"created the room","room":room,"by_id":public_id(owner)}));
                    return Ok((room.clone(), room_token(&room, &secret)));
                }
                "exists" => continue,
                _ => return user("the server has reached its room limit; try again later"),
            }
        }
        user("could not find a free room name; try another name")
    }

    /// Joins the room a token belongs to. Returns its name and whether this is a new member.
    pub async fn join_room(&self, id: &str, token: &str) -> Result<(String, bool)> {
        let Some((room, secret)) = parse_room_token(token) else {
            return user("that is not a room token. It starts with swb_ and comes from whoever created the room");
        };
        let r: String = self
            .run(lua::JOIN_ROOM, &[
                room.into(), id.into(), secret.into(), self.cfg.max_members.to_string(), self.cfg.ttl().to_string(),
            ])
            .await?;
        match r.as_str() {
            "joined" => {
                self.emit(|| json!({"t":"changed","what":"joined","room":room,"by_id":public_id(id)}));
                Ok((room.into(), true))
            }
            "already" => Ok((room.into(), false)),
            "full" => user("that room is full"),
            _ => user("that room token is not valid. It may have been replaced, or the room has expired; ask for a new one"),
        }
    }

    /// Gives the room a new token. Current members stay; the old token stops working.
    pub async fn rotate_room(&self, name: &str) -> Result<String> {
        let secret = random_id(16);
        self.set_room(name, &[("secret", secret.clone())]).await?;
        Ok(room_token(name, &secret))
    }

    pub async fn leave_room(&self, id: &str, name: &str) -> Result<bool> {
        let (n,): (i64,) = redis::pipe().atomic()
            .srem(format!("sb:room:{name}:members"), id)
            .srem(format!("sb:member_of:{id}"), name).ignore()
            .query_async(&mut self.con().await).await?;
        if n == 1 { self.emit(|| json!({"t":"changed","what":"left","room":name,"by_id":public_id(id)})) }
        Ok(n == 1)
    }

    pub async fn room(&self, name: &str) -> Result<Option<Room>> {
        let f: HashMap<String, String> = self.con().await.hgetall(format!("sb:room:{name}")).await?;
        if f.is_empty() {
            return Ok(None);
        }
        let members = self.con().await.smembers(format!("sb:room:{name}:members")).await?;
        Ok(Some(Room { name: name.into(), f, members }))
    }

    pub async fn member_room(&self, id: &str, name: &str) -> Result<Room> {
        match self.room(name).await? {
            Some(r) if r.members.iter().any(|m| m == id) => Ok(r),
            _ => user(format!("this session is not in a room called {name:?}. Call list_rooms to see its rooms, or join_room with a room token")),
        }
    }

    /// Rooms this session is in. Forgets rooms that expired.
    pub async fn my_rooms(&self, id: &str) -> Result<Vec<Room>> {
        let key = format!("sb:member_of:{id}");
        let mut names: Vec<String> = self.con().await.smembers(&key).await?;
        names.sort();
        let mut out = vec![];
        for n in names {
            match self.room(&n).await? {
                Some(r) if r.members.iter().any(|m| m == id) => out.push(r),
                _ => {
                    let _: () = self.con().await.srem(&key, &n).await?;
                }
            }
        }
        Ok(out)
    }

    pub async fn set_room(&self, name: &str, fields: &[(&str, String)]) -> Result<()> {
        let _: () = self.con().await.hset_multiple(format!("sb:room:{name}"), fields).await?;
        self.emit(|| json!({"t":"changed","room":name}));
        Ok(())
    }

    // ---- shared context, scratchpads and todos --------------------------------

    pub async fn board(&self, room: &str, kind: &str) -> Result<HashMap<String, String>> {
        Ok(self.con().await.hgetall(format!("sb:room:{room}:{kind}")).await?)
    }

    pub async fn board_names(&self, room: &str, kind: &str) -> Result<Vec<String>> {
        let mut n: Vec<String> = self.con().await.hkeys(format!("sb:room:{room}:{kind}")).await?;
        n.sort();
        Ok(n)
    }

    /// Reserves `n` todo numbers and returns the last. Numbers are never reused.
    pub async fn board_next_ids(&self, room: &str, n: usize) -> Result<u64> {
        Ok(self.con().await.hincr(format!("sb:room:{room}"), "todo_seq", n).await?)
    }

    /// Reads an item, lets `f` decide the new value (None deletes) and saves it only if
    /// nobody changed it in between; otherwise tries again with the newer value.
    pub async fn board_change<T>(
        &self, room: &str, id: &str, kind: &str, field: &str, max: usize,
        f: impl Fn(Option<&str>) -> Result<(Option<String>, String, T)>,
    ) -> Result<T> {
        for n in 0..25u64 {
            let cur: Option<String> = self.con().await.hget(format!("sb:room:{room}:{kind}"), field).await?;
            let (new, what, out) = f(cur.as_deref())?;
            let r: String = self.run(lua::BOARD_CHANGE, &[
                room.into(), id.into(), kind.into(), field.into(), cur.unwrap_or_default(), new.unwrap_or_default(),
                max.to_string(), self.cfg.ttl().to_string(), now_ms().to_string(), what.replace('\n', " "),
            ]).await?;
            match r.as_str() {
                "ok" => {
                    self.memory.board_changed();
                    self.emit(|| json!({"t":"board","room":room,"by_id":public_id(id),"what":if self.cfg.admin_sees_messages { what.as_str() } else { kind }}));
                    return Ok(out);
                }
                "full" => return user(format!("this room already has the most it can hold ({max}); delete something first")),
                "not_member" => return user("this session is no longer in that room"),
                _ => tokio::time::sleep(Duration::from_millis(5 + now_ms() % 20 + n * 5)).await,
            }
        }
        user("too many sessions are changing this at once; try again in a moment")
    }

    /// Marks everything in a room as seen, after the session was shown all of it.
    pub async fn board_seen(&self, id: &str, r: &Room) -> Result<()> {
        let rev = if r.get("rev").is_empty() { "0" } else { r.get("rev") };
        self.set(id, &[(&format!("seen:{}", r.name), rev.to_string())]).await
    }

    /// Room name, number of changes by others since last time, and the latest few.
    pub async fn board_news(&self, id: &str) -> Result<Vec<(String, u64, Vec<String>)>> {
        let Some(count) = self.memory.unread_news(id) else { return Ok(vec![]) };
        let r: Vec<String> = self.run(lua::BOARD_NEWS, &[id.into(), "6".into()]).await?;
        self.memory.news_read(id, count);
        Ok(r.split(String::is_empty).filter(|c| c.len() > 2)
            .map(|c| (c[0].clone(), c[1].parse().unwrap_or(0), c[2..].to_vec())).collect())
    }

    // ---- messages -----------------------------------------------------------

    pub async fn send(
        &self, from: &Agent, dest: &Dest, msg: &Message, key: Option<&str>,
    ) -> Result<Sent> {
        let (room, only) = match dest {
            Dest::Room(r) => (r.as_str(), &[][..]),
            Dest::Agents(a) => ("", a.as_slice()),
        };
        // An explicit key makes retries safe for a day. Without one, an identical
        // message to the same place within a minute is treated as a retry.
        let (dedupe, dedupe_ttl) = match key {
            Some(k) => (sha(&format!("k|{k}")), 86_400),
            None => (sha(&format!("b|{room}|{}|{}", only.join(","), msg.body)), 60),
        };
        let c = &self.cfg;
        let mut args = vec![
            from.id.clone(), room.into(),
            serde_json::to_string(msg).expect("messages always serialise"),
            dedupe, dedupe_ttl.to_string(), msg.at.to_string(),
            c.per_minute.to_string(), c.max_unattended.to_string(),
            c.inbox_cap.to_string(), c.log_cap.to_string(), c.ttl().to_string(),
        ];
        args.extend(only.iter().cloned());
        self.memory.set_guard_clear(&from.id, false);
        let r: Vec<String> = self.run(lua::SEND, &args).await?;
        let id = r[1].parse().unwrap_or(0);
        match r[0].as_str() {
            "sent" => {
                let recipients = r[2..].to_vec();
                // This is the push: the inbox is marked as changed, then its stream is woken.
                for a in &recipients {
                    self.memory.forget_inbox(a);
                    let _ = self.changed.send(a.clone());
                }
                self.emit(|| {
                    let mut v = crate::admin::message(self, id, msg);
                    v["t"] = json!("message");
                    v["from_id"] = json!(public_id(&from.id));
                    v["to_ids"] = recipients.iter().map(|r| public_id(r)).collect();
                    v
                });
                Ok(Sent { id, duplicate: false, recipients })
            }
            "duplicate" => Ok(Sent { id, duplicate: true, recipients: vec![] }),
            "missing" => user("that room or session no longer exists"),
            "not_member" => user("you are not in that room. Call join_room first"),
            "paused" => user("this room is paused, so nothing was sent. A member can resume it with update_room"),
            "rate" => user(format!("rate limit: at most {} messages a minute. Combine updates into one message", c.per_minute)),
            _ => user(format!(
                "loop guard: this session has sent {} messages with no input from its user, so nothing was sent. \
                 Stop messaging, summarise the discussion for your user and let them decide how to continue", c.max_unattended)),
        }
    }

    pub async fn take(&self, id: &str, lease: Duration, max_n: u64, max_chars: u64) -> Result<Batch> {
        if self.memory.inbox(id, now_ms()).is_some_and(|p| p.waiting == 0) {
            return Ok(Batch::default());
        }
        let version = self.memory.start_inbox_change(id);
        let r: Vec<String> = self
            .run(lua::TAKE, &[
                id.into(), now_ms().to_string(), lease.as_millis().to_string(),
                max_n.to_string(), max_chars.to_string(),
            ])
            .await?;
        let left = Pending::read(&r);
        self.memory.finish_inbox_change(id, &left, version);
        let mut messages = vec![];
        for c in r[5..].chunks_exact(3) {
            match (c[0].parse(), serde_json::from_str(&c[1][1..])) {
                (Ok(id), Ok(msg)) => messages.push(Delivered { id, msg, redelivered: c[2] == "1" }),
                _ => tracing::error!(seq = %c[0], "skipping an unreadable message"),
            }
        }
        Ok(Batch { messages, waiting: left.waiting, dropped: r[4].parse().unwrap_or(0) })
    }

    pub async fn ack(&self, id: &str, through: u64, seqs: &[u64]) -> Result<u64> {
        if through == 0 && seqs.is_empty() {
            return Ok(0);
        }
        // Nothing waiting and nothing handed out means nothing to confirm.
        if self.memory.inbox(id, now_ms()).is_some_and(|p| p.waiting == 0 && p.retry_at.is_none()) {
            return Ok(0);
        }
        let mut args = vec![id.to_string(), through.to_string(), now_ms().to_string()];
        args.extend(seqs.iter().map(u64::to_string));
        let version = self.memory.start_inbox_change(id);
        let r: Vec<String> = self.run(lua::ACK, &args).await?;
        self.memory.finish_inbox_change(id, &Pending::read(&r), version);
        let n = r[4].parse().unwrap_or(0);
        if n > 0 { self.emit(|| json!({"t":"read","by_id":public_id(id),"through":through,"ids":seqs})) }
        Ok(n)
    }

    pub async fn pending(&self, id: &str) -> Result<Pending> {
        if let Some(p) = self.memory.inbox(id, now_ms()) {
            return Ok(p);
        }
        let version = self.memory.inbox_version(id);
        let r: Vec<String> = self.run(lua::PENDING, &[id.into(), now_ms().to_string()]).await?;
        let p = Pending::read(&r);
        self.memory.learn_inbox(id, &p, version);
        Ok(p)
    }

    /// Newest `limit` messages before `before` (0 = latest), oldest first.
    pub async fn history(&self, log: &str, before: u64, limit: isize) -> Result<Vec<Delivered>> {
        let max = if before == 0 { "+inf".to_string() } else { format!("({before}") };
        let rows: Vec<(String, f64)> =
            self.con().await.zrevrangebyscore_limit_withscores(log, max, "-inf", 0, limit).await?;
        Ok(rows
            .into_iter()
            .rev()
            .filter_map(|(m, s)| {
                serde_json::from_str(&m).ok().map(|msg| Delivered { id: s as u64, msg, redelivered: false })
            })
            .collect())
    }

    // ---- for the dashboard ----------------------------------------------------

    pub async fn agent_ids(&self) -> Result<Vec<String>> {
        Ok(self.con().await.zrevrange("sb:agents", 0, 999).await?)
    }

    /// The most recently active sessions, with when they were last active.
    pub async fn all_agents(&self, max: isize) -> Result<Vec<(Agent, u64)>> {
        let ids: Vec<(String, f64)> = self.con().await.zrevrange_withscores("sb:agents", 0, max - 1).await?;
        let unknown: Vec<_> = ids.iter().filter(|(i, _)| self.memory.fields(i).is_none()).map(|(i, _)| (i, self.memory.fields_version(i))).collect();
        if !unknown.is_empty() {
            let mut p = redis::pipe();
            for (i, _) in &unknown { p.hgetall(format!("sb:agent:{i}")); }
            let rows: Vec<HashMap<String, String>> = p.query_async(&mut self.con().await).await?;
            for ((i, version), f) in unknown.iter().zip(&rows) {
                if !f.is_empty() { self.memory.learn_fields(i, f, *version) }
            }
        }
        let mut out = vec![];
        for (i, at) in &ids {
            // Expired sessions are not in memory now, and must not cost a request each.
            if self.memory.fields(i).is_some() && let Some(a) = self.agent(i).await? {
                out.push((a, self.memory.last_seen(i).unwrap_or(0).max(*at as u64)));
            }
        }
        Ok(out)
    }

    /// The most recently active rooms, and the latest messages of the first `with_messages`.
    pub async fn all_rooms(&self, max: isize, with_messages: usize, each: isize) -> Result<(Vec<(Room, u64)>, Vec<Delivered>)> {
        let names: Vec<(String, f64)> = self.con().await.zrevrange_withscores("sb:rooms", 0, max - 1).await?;
        if names.is_empty() {
            return Ok((vec![], vec![]));
        }
        let (mut p, mut q) = (redis::pipe(), redis::pipe());
        for (n, _) in &names { p.hgetall(format!("sb:room:{n}")).smembers(format!("sb:room:{n}:members")); }
        for (n, _) in names.iter().take(with_messages) { q.zrevrange_withscores(Self::room_log(n), 0, each - 1); }
        let mut con = self.con().await;
        let rows: Vec<redis::Value> = p.query_async(&mut con).await?;
        let logs: Vec<Vec<(String, f64)>> = q.query_async(&mut con).await?;
        let mut rooms = vec![];
        for ((name, at), r) in names.into_iter().zip(rows.chunks_exact(2)) {
            let f: HashMap<String, String> = redis::from_redis_value(r[0].clone()).map_err(redis::RedisError::from)?;
            if !f.is_empty() {
                rooms.push((Room { name, f, members: redis::from_redis_value(r[1].clone()).map_err(redis::RedisError::from)? }, at as u64));
            }
        }
        Ok((rooms, Self::sorted(logs)))
    }

    pub async fn direct_messages(&self, id: &str, others: &[String], each: isize) -> Result<Vec<Delivered>> {
        if others.is_empty() {
            return Ok(vec![]);
        }
        let mut p = redis::pipe();
        for o in others { p.zrevrange_withscores(Self::dm_log(id, o), 0, each - 1); }
        Ok(Self::sorted(p.query_async(&mut self.con().await).await?))
    }

    /// Several logs as one, oldest first. One message to two sessions is in two logs.
    fn sorted(logs: Vec<Vec<(String, f64)>>) -> Vec<Delivered> {
        let all: std::collections::BTreeMap<u64, Message> = logs.into_iter().flatten()
            .filter_map(|(m, s)| Some((s as u64, serde_json::from_str(&m).ok()?))).collect();
        all.into_iter().map(|(id, msg)| Delivered { id, msg, redelivered: false }).collect()
    }

    pub async fn delete_room(&self, r: &Room) -> Result<()> {
        let mut p = redis::pipe();
        p.atomic();
        for m in &r.members { p.srem(format!("sb:member_of:{m}"), &r.name).ignore(); }
        for s in ["", ":members", ":log", ":context", ":pads", ":todos", ":activity"] { p.del(format!("sb:room:{}{s}", r.name)).ignore(); }
        p.zrem("sb:rooms", &r.name).ignore();
        Ok(p.query_async(&mut self.con().await).await?)
    }

    /// Removes a session everywhere. If its Claude is still open, it starts afresh at its next prompt.
    pub async fn delete_agent(&self, a: &Agent) -> Result<()> {
        let (rooms, holder): (Vec<String>, Option<String>) = redis::pipe()
            .smembers(format!("sb:member_of:{}", a.id)).get(format!("sb:name:{}", a.name())).query_async(&mut self.con().await).await?;
        let mut p = redis::pipe();
        p.atomic();
        for r in &rooms { p.srem(format!("sb:room:{r}:members"), &a.id).ignore(); }
        if holder.as_deref() == Some(&a.id) { p.del(format!("sb:name:{}", a.name())).ignore(); }
        for k in ["agent", "member_of", "inbox", "lease", "auto"] { p.del(format!("sb:{k}:{}", a.id)).ignore(); }
        p.del(format!("sb:session:{}:{}", a.get("machine"), a.get("sid"))).zrem("sb:agents", &a.id).ignore();
        let _: () = p.query_async(&mut self.con().await).await?;
        self.memory.forget_ids(&[&format!("{}:{}", a.get("machine"), a.get("sid"))]);
        self.memory.forget_fields(&a.id);
        self.memory.forget_inbox(&a.id);
        let _ = self.changed.send(a.id.clone());
        Ok(())
    }

    pub fn room_log(name: &str) -> String {
        format!("sb:room:{name}:log")
    }
    pub fn dm_log(a: &str, b: &str) -> String {
        let (a, b) = if a < b { (a, b) } else { (b, a) };
        format!("sb:dm:{a}:{b}:log")
    }
}

pub fn room_token(room: &str, secret: &str) -> String {
    format!("swb_{secret}_{room}")
}

pub fn parse_room_token(token: &str) -> Option<(&str, &str)> {
    let rest = token.trim().strip_prefix("swb_")?;
    let (secret, room) = (rest.get(..32)?, rest.get(32..)?.strip_prefix('_')?);
    (secret.chars().all(|c| c.is_ascii_hexdigit()) && !room.is_empty() && slug(room) == room).then_some((room, secret))
}

/// Rejects text that contains a recognisable credential, before it is stored or relayed.
pub fn check_secrets(text: &str) -> Result<()> {
    const PREFIXES: &[(&str, usize)] = &[
        ("sk-ant-", 20), ("sk-proj-", 20), ("sk_live_", 16), ("rk_live_", 16), ("AKIA", 16), ("ASIA", 16),
        ("ghp_", 30), ("gho_", 30), ("ghs_", 30), ("github_pat_", 30), ("glpat-", 18), ("xoxb-", 20), ("xoxp-", 20),
        ("npm_", 30), ("AIza", 30), ("dop_v1_", 40), ("sb_", 60), ("swb_", 32), ("a_", 32),
    ];
    let mut hit = text.contains("PRIVATE KEY-----");
    for (p, min) in PREFIXES {
        for (i, _) in text.match_indices(p) {
            let boundary = !text[..i].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            let tail = text[i + p.len()..].chars().take_while(|c| c.is_ascii_alphanumeric() || "-_".contains(*c)).count();
            hit |= boundary && tail >= *min;
        }
    }
    if hit {
        return user("nothing was sent: the text contains what looks like a secret key or token. Refer to it by name instead (for example the environment variable) and send again");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_are_safe() {
        assert_eq!(slug("  #Auth Room!! "), "auth-room");
        assert_eq!(slug("a:b/../c"), "a-b-c");
        assert_eq!(slug("日本"), "");
        assert!(slug(&"x".repeat(100)).len() <= 40);
        assert!(valid_name("room", "!").is_err());
    }

    #[test]
    fn room_tokens_round_trip() {
        let s = "0123456789abcdef0123456789abcdef";
        let t = room_token("auth_x-7f3a", s);
        assert_eq!(parse_room_token(&format!(" {t}\n")), Some(("auth_x-7f3a", s)));
        for bad in ["", "swb_", "swb_zz", "swb_0123456789abcdef0123456789abcdef_", "swb_0123456789abcdef0123456789abcdef_a:b", "swb_日本語日本語日本語日本語日本語"] {
            assert!(parse_room_token(bad).is_none(), "{bad}");
        }
        assert!(check_secrets(&t).is_err());
    }

    #[test]
    fn secrets_are_blocked_without_false_alarms() {
        assert!(check_secrets(&format!("use ghp_{}", "a1".repeat(18))).is_err());
        assert!(check_secrets("-----BEGIN RSA PRIVATE KEY-----").is_err());
        assert!(check_secrets(&format!("key={}{}", "AKIA", "ABCDEFGHIJKLMNOP")).is_err());
        assert!(check_secrets("the npm_config_registry variable and AKIA prefix, task-sk-ant-farm").is_ok());
    }
}
