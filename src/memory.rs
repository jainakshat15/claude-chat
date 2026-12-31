//! What the server already knows, so it does not have to ask Redis again.
//!
//! This process makes every change itself, so it can push instead of poll: a send
//! marks the recipient's inbox as changed and wakes its stream, and until then an
//! empty inbox is known to be empty. Redis stays the only lasting store. Nothing here
//! needs saving; after a restart it fills up again on first use.
//!
//! Each cached value has a version. A reader notes it before asking Redis and stores the
//! answer only if it is unchanged, so an answer older than a write is never kept.

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};

use crate::store::Pending;

/// Safety net against changes made behind the server's back, such as an expired key.
const TRUST: Duration = Duration::from_secs(3600);
/// Beyond this many entries the memory starts afresh rather than growing without limit.
const MAX_ENTRIES: usize = 20_000;

struct Kept<T> {
    value: T,
    at: Instant,
}
impl<T> Kept<T> {
    fn new(value: T) -> Option<Self> {
        Some(Self { value, at: Instant::now() })
    }
    fn fresh(&self) -> bool {
        self.at.elapsed() < TRUST
    }
}

#[derive(Default)]
struct Session {
    fields: Option<Kept<HashMap<String, String>>>,
    fields_version: u64,
    inbox: Option<Kept<Pending>>,
    inbox_version: u64,
    busy: bool,
    streak: u64,
    last_seen: u64,
    /// When last_seen and the expiry times were last written to Redis.
    saved: u64,
    /// True once a person's input has cleared the loop guard and nothing was sent since.
    guard_clear: bool,
    /// Board changes up to this count have been looked at.
    news: u64,
}

#[derive(Default)]
struct State {
    /// "install:claude session id" -> session, or None when it is known not to exist.
    ids: HashMap<String, Kept<Option<String>>>,
    ids_version: u64,
    sessions: HashMap<String, Session>,
    /// Counts context, scratchpad and todo changes in all rooms.
    board: u64,
    redis_ok: Option<Instant>,
    last_command: Option<Instant>,
}

#[derive(Default)]
pub struct Memory(Mutex<State>);

impl Memory {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn with<T>(&self, id: &str, f: impl FnOnce(&mut Session) -> T) -> T {
        let mut s = self.state();
        if s.sessions.len() >= MAX_ENTRIES && !s.sessions.contains_key(id) {
            s.sessions.clear();
        }
        f(s.sessions.entry(id.into()).or_default())
    }

    /// After a Redis error nobody knows which writes went through, so ask again.
    pub fn doubt(&self) {
        let mut s = self.state();
        s.ids.clear();
        s.ids_version += 1;
        s.board += 1;
        s.redis_ok = None;
        for x in s.sessions.values_mut() {
            (x.fields, x.inbox, x.guard_clear) = (None, None, false);
            x.fields_version += 1;
            x.inbox_version += 1;
        }
    }

    pub fn quiet_for(&self) -> Duration {
        self.state().last_command.map_or(Duration::MAX, |t| t.elapsed())
    }
    pub fn used(&self) {
        self.state().last_command = Some(Instant::now());
    }

    pub fn redis_ok(&self, within: Duration) -> bool {
        self.state().redis_ok.is_some_and(|t| t.elapsed() < within)
    }
    pub fn set_redis_ok(&self) {
        self.state().redis_ok = Some(Instant::now());
    }

    // ---- which session a Claude session id belongs to

    /// Outer None: not known. Inner None: known not to exist.
    pub fn id(&self, key: &str) -> Option<Option<String>> {
        self.state().ids.get(key).filter(|k| k.fresh()).map(|k| k.value.clone())
    }
    pub fn ids_version(&self) -> u64 {
        self.state().ids_version
    }
    pub fn learn_id(&self, key: &str, id: Option<String>, version: u64) {
        let mut s = self.state();
        if s.ids_version != version { return }
        if s.ids.len() >= MAX_ENTRIES { s.ids.clear() }
        s.ids.insert(key.into(), Kept { value: id, at: Instant::now() });
    }
    pub fn forget_ids(&self, keys: &[&str]) {
        let mut s = self.state();
        s.ids_version += 1;
        for k in keys { s.ids.remove(*k); }
    }

    // ---- name, repo, status and so on

    pub fn fields(&self, id: &str) -> Option<HashMap<String, String>> {
        self.with(id, |s| s.fields.as_ref().filter(|k| k.fresh()).map(|k| k.value.clone()))
    }
    pub fn fields_version(&self, id: &str) -> u64 {
        self.with(id, |s| s.fields_version)
    }
    pub fn learn_fields(&self, id: &str, f: &HashMap<String, String>, version: u64) {
        self.with(id, |s| if s.fields_version == version { s.fields = Kept::new(f.clone()) })
    }
    pub fn forget_fields(&self, id: &str) {
        self.with(id, |s| { s.fields = None; s.fields_version += 1 })
    }

    // ---- inbox

    /// What is waiting, if that is known and no unconfirmed delivery has run out since.
    pub fn inbox(&self, id: &str, now: u64) -> Option<Pending> {
        self.with(id, |s| s.inbox.as_ref().filter(|k| k.fresh() && k.value.retry_at.is_none_or(|t| now < t)).map(|k| k.value.clone()))
    }
    pub fn inbox_version(&self, id: &str) -> u64 {
        self.with(id, |s| s.inbox_version)
    }
    pub fn learn_inbox(&self, id: &str, p: &Pending, version: u64) {
        self.with(id, |s| if s.inbox_version == version { s.inbox = Kept::new(p.clone()) })
    }
    pub fn forget_inbox(&self, id: &str) {
        self.with(id, |s| { s.inbox = None; s.inbox_version += 1 })
    }

    /// Call before a delivery or confirmation, and pass the result to `finish_inbox_change`.
    pub fn start_inbox_change(&self, id: &str) -> u64 {
        self.with(id, |s| { s.inbox = None; s.inbox_version += 1; s.inbox_version })
    }
    /// Keeps what is left, unless something else touched the inbox in the meantime.
    /// Also outdates answers to anyone who asked before the change.
    pub fn finish_inbox_change(&self, id: &str, left: &Pending, version: u64) {
        self.with(id, |s| {
            s.inbox = if s.inbox_version == version { Kept::new(left.clone()) } else { None };
            s.inbox_version += 1;
        })
    }

    // ---- activity; only `last_seen` ever reaches Redis, about once an hour

    pub fn activity(&self, id: &str) -> (bool, u64) {
        self.with(id, |s| (s.busy, s.streak))
    }
    pub fn set_busy(&self, id: &str, busy: bool) {
        self.with(id, |s| s.busy = busy)
    }
    pub fn set_streak(&self, id: &str, streak: u64) {
        self.with(id, |s| s.streak = streak)
    }
    pub fn last_seen(&self, id: &str) -> Option<u64> {
        self.with(id, |s| (s.last_seen > 0).then_some(s.last_seen))
    }
    pub fn learn_last_seen(&self, id: &str, at: u64) {
        self.with(id, |s| s.last_seen = s.last_seen.max(at))
    }
    /// Notes activity. True when it is time to write it to Redis.
    pub fn seen(&self, id: &str, now: u64) -> bool {
        self.with(id, |s| {
            s.last_seen = now;
            now.saturating_sub(s.saved) > 3_600_000
        })
    }
    pub fn saved(&self, id: &str, now: u64) {
        self.with(id, |s| s.saved = now)
    }

    pub fn guard_clear(&self, id: &str) -> bool {
        self.with(id, |s| s.guard_clear)
    }
    pub fn set_guard_clear(&self, id: &str, clear: bool) {
        self.with(id, |s| s.guard_clear = clear)
    }

    // ---- context, scratchpad and todo changes

    pub fn board_changed(&self) {
        self.state().board += 1;
    }
    /// The current count if this session has not looked since it changed.
    pub fn unread_news(&self, id: &str) -> Option<u64> {
        let now = self.state().board + 1;
        self.with(id, |s| (s.news != now).then_some(now))
    }
    pub fn news_read(&self, id: &str, count: u64) {
        self.with(id, |s| s.news = count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn empty() -> Pending {
        Pending { waiting: 0, newest: 0, first: None, retry_at: None }
    }
    #[test]
    fn an_answer_older_than_a_write_is_not_kept() {
        let m = Memory::default();
        let v = m.inbox_version("a");
        m.forget_inbox("a"); // A message arrives while Redis is being asked.
        m.learn_inbox("a", &empty(), v);
        assert!(m.inbox("a", 0).is_none());
        m.learn_inbox("a", &empty(), m.inbox_version("a"));
        assert!(m.inbox("a", 0).is_some());
        let (reader, change) = (m.inbox_version("a"), m.start_inbox_change("a"));
        m.finish_inbox_change("a", &empty(), change);
        assert!(m.inbox("a", 0).is_some());
        m.learn_inbox("a", &Pending { waiting: 9, ..empty() }, reader);
        assert_eq!(m.inbox("a", 0).unwrap().waiting, 0);
        let change = m.start_inbox_change("a");
        m.forget_inbox("a"); // A message arrives during a delivery.
        m.finish_inbox_change("a", &empty(), change);
        assert!(m.inbox("a", 0).is_none());
        m.learn_inbox("a", &empty(), m.inbox_version("a"));
        m.doubt();
        assert!(m.inbox("a", 0).is_none());
        let v = m.ids_version();
        m.forget_ids(&["k"]);
        m.learn_id("k", None, v);
        assert!(m.id("k").is_none());
    }
    #[test]
    fn an_unconfirmed_delivery_is_looked_at_again_when_it_runs_out() {
        let m = Memory::default();
        m.learn_inbox("a", &Pending { retry_at: Some(100), ..empty() }, 0);
        assert!(m.inbox("a", 99).is_some() && m.inbox("a", 100).is_none());
    }
}
