//! What a room shares besides messages: context (lasting facts), scratchpads
//! (working drafts) and todos. Each item is one JSON field in a Redis hash, and
//! every edit is a compare-and-set, so simultaneous edits never overwrite each other.

use std::collections::{BTreeMap, HashMap, HashSet};

use rmcp::model::Tool;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    mcp::{Tools, one_line, parse, text, tool, wire},
    render::{TRUST, ago, neutralise},
    store::{Agent, Dest, Message, Result, Room, Store, check_secrets, now_ms, random_id, slug, user, valid_name},
};

pub struct Kind {
    key: &'static str,
    label: &'static str,
    max_items: usize,
    max_chars: usize,
}
const CONTEXT: Kind = Kind { key: "context", label: "context entry", max_items: 50, max_chars: 8000 };
const PADS: Kind = Kind { key: "pads", label: "scratchpad", max_items: 20, max_chars: 20_000 };
const TODOS: &str = "todos";
const MAX_TODOS: usize = 200;
const MAX_COMMENTS: usize = 50;
const MAX_BLOCKERS: usize = 20;

#[derive(Clone, Serialize, Deserialize)]
struct Doc {
    text: String,
    version: u64,
    by: String,
    at: u64,
}

/// The id follows a session through renames; the name is kept for when it has expired.
#[derive(Clone, Serialize, Deserialize)]
struct Who {
    id: String,
    name: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Blocker {
    id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    todo: Option<u64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    text: String,
    by: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Comment {
    by: String,
    at: u64,
    text: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Todo {
    id: u64,
    title: String,
    details: String,
    status: String,
    assigned: Vec<Who>,
    creator: Who,
    blockers: Vec<Blocker>,
    comments: Vec<Comment>,
    /// Number of the next blocker.
    next: u64,
    at: u64,
    by: String,
}
type Todos = BTreeMap<u64, Todo>;

impl Todo {
    /// Text blockers hold until removed; a todo blocker holds until that todo is done or deleted.
    fn open_blockers(&self, all: &Todos) -> usize {
        self.blockers.iter().filter(|b| b.todo.is_none_or(|t| all.get(&t).is_some_and(|t| t.status != "done"))).count()
    }
    fn blocked(&self, all: &Todos) -> bool {
        self.status != "done" && self.open_blockers(all) > 0
    }
    fn involved(&self) -> impl Iterator<Item = String> {
        self.assigned.iter().chain([&self.creator]).map(|w| w.id.clone())
    }
    fn view(&self, all: &Todos, names: &HashMap<String, String>, full: bool) -> Value {
        let who = |w: &Who| names.get(&w.id).unwrap_or(&w.name).clone();
        let mut v = json!({"id":self.id,"title":self.title,"status":self.status,
            "assigned":self.assigned.iter().map(who).collect::<Vec<_>>(),"updated":format!("{} by {}", ago(self.at), self.by)});
        if self.blocked(all) { v["blocked"] = json!(true) }
        if !self.blockers.is_empty() {
            v["blockers"] = self.blockers.iter().map(|b| match b.todo {
                Some(t) => json!({"id":b.id,"todo":t,"title":all.get(&t).map(|t| t.title.as_str()).unwrap_or("(deleted)"),
                    "open":all.get(&t).is_some_and(|t| t.status != "done")}),
                None => json!({"id":b.id,"text":b.text,"open":true,"by":b.by}),
            }).collect();
        }
        if full {
            v["details"] = json!(self.details);
            v["created_by"] = json!(who(&self.creator));
            v["comments"] = self.comments.iter().map(|c| json!({"by":c.by,"at":ago(c.at),"text":c.text})).collect();
        } else {
            if !self.details.is_empty() { v["details"] = json!(clip(&self.details, 200)) }
            if !self.comments.is_empty() { v["comments"] = json!(self.comments.len()) }
        }
        v
    }
}

fn clip(s: &str, n: usize) -> String {
    let mut out: String = s.chars().take(n).collect();
    if out.len() < s.len() { out.push('…') }
    out
}

/// True if making `from` wait for `to` would make some todo wait for itself.
fn makes_cycle(all: &Todos, from: u64, to: u64) -> bool {
    let (mut todo, mut seen) = (vec![to], HashSet::new());
    while let Some(t) = todo.pop() {
        if t == from { return true }
        if seen.insert(t) && let Some(t) = all.get(&t) { todo.extend(t.blockers.iter().filter_map(|b| b.todo)) }
    }
    false
}

/// Whole texts while they fit the budget; after that only a preview, to be read by name.
fn docs(m: &BTreeMap<String, Doc>, mut budget: usize) -> Value {
    m.iter().map(|(name, d)| {
        let mut v = json!({"name":name,"version":d.version,"updated":format!("{} by {}", ago(d.at), d.by)});
        if d.text.len() <= budget {
            budget -= d.text.len();
            v["text"] = json!(d.text);
        } else {
            v["preview"] = json!(clip(&d.text, 160));
            v["characters"] = json!(d.text.chars().count());
        }
        v
    }).collect()
}

/// Everything on a room's board for the dashboard. Session ids are left out: they are credentials.
pub async fn admin_view(st: &Store, r: &Room) -> Result<Value> {
    let show = st.cfg.admin_sees_messages;
    let (mut out, names) = (json!({}), st.names(&r.members).await?);
    for k in [&CONTEXT, &PADS] {
        let m: BTreeMap<String, Doc> = st.board(&r.name, k.key).await?.into_iter().filter_map(|(n, v)| Some((n, serde_json::from_str(&v).ok()?))).collect();
        out[k.key] = m.iter().map(|(n, d)| json!({"name":n,"version":d.version,"by":d.by,"at":d.at,"characters":d.text.chars().count(),"text":if show { d.text.as_str() } else { "" }})).collect();
    }
    let all: Todos = st.board(&r.name, TODOS).await?.into_values().filter_map(|v| serde_json::from_str::<Todo>(&v).ok()).map(|t| (t.id, t)).collect();
    out["todos"] = all.values().map(|t| {
        let mut v = t.view(&all, &names, true);
        v["at"] = json!(t.at);
        if !show { for k in ["title", "details"] { v[k] = json!("") } v["comments"] = json!([]); v["blockers"] = json!([]); }
        v
    }).collect();
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadDoc { session: String, room: String, name: Option<String> }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteDoc { session: String, room: String, name: Option<String>, text: String, #[serde(default)] mode: Mode, old_text: Option<String>, version: Option<u64> }
#[derive(Deserialize, Default, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Mode { #[default] Set, Append, Edit }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteDoc { session: String, room: String, name: String }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoomOnly { session: String, room: String }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListTodos { session: String, room: String, id: Option<u64>, status: Option<String>, assigned: Option<String> }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddTodos { session: String, room: String, todos: Vec<NewTodo> }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewTodo { title: String, #[serde(default)] details: String, #[serde(default)] assign: Vec<String>, #[serde(default)] blockers: Vec<String> }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateTodo {
    session: String, room: String, id: u64, title: Option<String>, details: Option<String>, status: Option<String>,
    assign: Option<Vec<String>>, #[serde(default)] add_blockers: Vec<String>, #[serde(default)] remove_blockers: Vec<u64>, comment: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TodoId { session: String, room: String, id: u64 }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommentTodo { session: String, room: String, id: u64, text: String }

pub fn tools() -> Vec<Tool> {
    let s = json!({"type":"string","description":"This session's Switchboard handle (a_...)"});
    let room = json!({"type":"string","description":"Room name"});
    let id = json!({"type":"integer","minimum":1,"description":"Todo number"});
    let names = json!({"type":"array","items":{"type":"string"},"maxItems":10,"description":"Session names; \"me\" is this session. Replaces the current assignees; [] unassigns"});
    let blockers = json!({"type":"array","items":{"type":"string"},"maxItems":20,"description":"What it is waiting for: \"#4\" for todo 4 (clears itself when that is done) or a short text (stays until removed)"});
    let write = |name: Value, max: usize| json!({"session":s,"room":room,"name":name,
        "text":{"type":"string","description":format!("The content, or the replacement when mode is edit. At most {max} characters in total")},
        "mode":{"type":"string","enum":["set","append","edit"],"description":"set (default) writes the whole text; append adds to the end; edit replaces old_text with text. Prefer append and edit: they keep other sessions' changes"},
        "old_text":{"type":"string","description":"For edit: the exact text to replace; it must occur once"},
        "version":{"type":"integer","minimum":1,"description":"For set on something that exists: the version you read. Refused if it has changed since"}});
    vec![
        tool("room_overview", "Everything a room shares, in one call: topic, members and their status, context, scratchpad list, open todos and recent messages. Call it when starting work for a room, and after your context was compacted.",
            json!({"session":s,"room":room}), &["session","room"], true, true),
        tool("read_context", "Read the room's shared context: lasting facts every member relies on, such as decisions, API contracts, conventions and environments. Leave out `name` for all entries.",
            json!({"session":s,"room":room,"name":{"type":"string"}}), &["session","room"], true, true),
        tool("write_context", "Create or change one entry of the room's shared context. One subject per entry, e.g. auth-api or decisions. Keep only what is true now.",
            write(json!({"type":"string","description":"Entry name"}), CONTEXT.max_chars), &["session","room","name","text"], false, false),
        tool("delete_context", "Delete one entry of the room's shared context, for example because it no longer holds.",
            json!({"session":s,"room":room,"name":{"type":"string"}}), &["session","room","name"], false, true),
        tool("read_scratchpad", "Read a room scratchpad: shared space for drafts, findings, logs and plans in progress. Leave out `name` to list them all.",
            json!({"session":s,"room":room,"name":{"type":"string"}}), &["session","room"], true, true),
        tool("write_scratchpad", "Create or change a room scratchpad. Move conclusions that should last into the context.",
            write(json!({"type":"string","description":"Scratchpad name; default main"}), PADS.max_chars), &["session","room","text"], false, false),
        tool("delete_scratchpad", "Delete a room scratchpad.",
            json!({"session":s,"room":room,"name":{"type":"string"}}), &["session","room","name"], false, true),
        tool("list_todos", "List the room's shared todos. Shows unfinished ones unless `status` says otherwise. Give `id` for one todo with its full details and comments.",
            json!({"session":s,"room":room,"id":id,"status":{"type":"string","enum":["open","todo","in_progress","blocked","done","all"]},
                   "assigned":{"type":"string","description":"Only todos of this session name; \"me\", or \"nobody\" for ones free to take"}}), &["session","room"], true, true),
        tool("add_todos", "Add todos to the room's shared list. Assigned sessions are told at once. Make each one something a single session can finish.",
            json!({"session":s,"room":room,"todos":{"type":"array","minItems":1,"maxItems":20,"items":{"type":"object","additionalProperties":false,"required":["title"],"properties":{
                "title":{"type":"string"},"details":{"type":"string","description":"What done means, plus the files, branch or links needed"},"assign":names,"blockers":blockers}}}}),
            &["session","room","todos"], false, false),
        tool("claim_todo", "Take a todo: assigns it to this session and marks it in_progress. Refused if someone else has it or it is blocked, so two sessions never do the same work. Always claim before starting.",
            json!({"session":s,"room":room,"id":id}), &["session","room","id"], false, true),
        tool("update_todo", "Change a todo; only the fields given change. The people involved are told when it is assigned, blocked, unblocked or done.",
            json!({"session":s,"room":room,"id":id,"title":{"type":"string"},"details":{"type":"string"},
                   "status":{"type":"string","enum":["todo","in_progress","done"],"description":"Blocked is not a status: it follows from open blockers"},
                   "assign":names,"add_blockers":blockers,"remove_blockers":{"type":"array","items":{"type":"integer"},"description":"Ids of blockers that are resolved"},
                   "comment":{"type":"string","description":"Added along with the change, e.g. the commit that finished it"}}),
            &["session","room","id"], false, true),
        tool("comment_todo", "Add a comment to a todo: progress, a question or a result. Its creator and assignees are told at once.",
            json!({"session":s,"room":room,"id":id,"text":{"type":"string"}}), &["session","room","id","text"], false, false),
        tool("delete_todo", "Delete a todo created by mistake or no longer wanted. Mark finished ones done instead.",
            json!({"session":s,"room":room,"id":id}), &["session","room","id"], false, true),
    ]
}

/// Lines for the introduction a session gets after a resume, /clear or compaction.
pub async fn brief(st: &Store, me: &Agent, r: &Room) -> Result<String> {
    let mut parts = vec![];
    for k in [&CONTEXT, &PADS] {
        let names = st.board_names(&r.name, k.key).await?;
        if !names.is_empty() { parts.push(format!("{}: {}", k.key.replace("pads", "scratchpads"), clip(&names.join(", "), 200))) }
    }
    let all = todos(st, &r.name).await?;
    let mine: Vec<_> = all.values().filter(|t| t.status != "done" && t.assigned.iter().any(|w| w.id == me.id))
        .take(5).map(|t| format!("#{} {}", t.id, clip(&t.title, 80))).collect();
    let free = all.values().filter(|t| t.status != "done" && t.assigned.is_empty()).count();
    if !mine.is_empty() { parts.push(format!("todos assigned to this session: {}", mine.join("; "))) }
    if free > 0 { parts.push(format!("{free} todos free to claim")) }
    Ok(if parts.is_empty() { String::new() } else { format!("Room {} has {}.", r.name, parts.join(" | ")) })
}

async fn load_docs(st: &Store, r: &Room, k: &Kind) -> Result<BTreeMap<String, Doc>> {
    let mut m: BTreeMap<String, Doc> = st.board(&r.name, k.key).await?
        .into_iter().filter_map(|(n, v)| Some((n, serde_json::from_str(&v).ok()?))).collect();
    // Rooms made before 0.6 kept one text called notes.
    if k.key == CONTEXT.key && !r.get("notes").is_empty() && !m.contains_key("notes") {
        m.insert("notes".into(), Doc { text: neutralise(r.get("notes")), version: 1, by: "an earlier version".into(), at: now_ms() });
    }
    Ok(m)
}

async fn todos(st: &Store, room: &str) -> Result<Todos> {
    Ok(st.board(room, TODOS).await?.values().filter_map(|v| serde_json::from_str::<Todo>(v).ok()).map(|t| (t.id, t)).collect())
}

fn blocker(s: &str) -> Result<(Option<u64>, String)> {
    let s = neutralise(&one_line("a blocker", s, 300)?);
    if s.is_empty() { return user("a blocker is empty") }
    Ok(match s.strip_prefix('#').and_then(|n| n.parse().ok()) { Some(n) => (Some(n), String::new()), None => (None, s) })
}

impl Tools {
    pub async fn board_call(&self, name: &str, args: Value) -> Result<Value> {
        match name {
            "room_overview" => {
                let p: RoomOnly = parse(args)?;
                let (me, r) = self.enter(&p.session, &p.room).await?;
                self.overview(&me, &r).await
            }
            "read_context" => self.read_doc(&CONTEXT, parse(args)?).await,
            "write_context" => self.write_doc(&CONTEXT, parse(args)?).await,
            "delete_context" => self.delete_doc(&CONTEXT, parse(args)?).await,
            "read_scratchpad" => self.read_doc(&PADS, parse(args)?).await,
            "write_scratchpad" => self.write_doc(&PADS, parse(args)?).await,
            "delete_scratchpad" => self.delete_doc(&PADS, parse(args)?).await,
            "list_todos" => self.list_todos(parse(args)?).await,
            "add_todos" => self.add_todos(parse(args)?).await,
            "claim_todo" => self.claim_todo(parse(args)?).await,
            "update_todo" => self.update_todo(parse(args)?).await,
            "comment_todo" => {
                let p: CommentTodo = parse(args)?;
                if p.text.trim().is_empty() { return user("the comment is empty") }
                self.update_todo(UpdateTodo {
                    session: p.session, room: p.room, id: p.id, comment: Some(p.text), title: None, details: None,
                    status: None, assign: None, add_blockers: vec![], remove_blockers: vec![],
                }).await
            }
            "delete_todo" => self.delete_todo(parse(args)?).await,
            _ => unreachable!("checked by call_tool"),
        }
    }

    async fn enter(&self, session: &str, room: &str) -> Result<(Agent, Room)> {
        let me = self.me(session).await?;
        let r = self.store.member_room(&me.id, &slug(room)).await?;
        Ok((me, r))
    }

    pub async fn overview(&self, me: &Agent, r: &Room) -> Result<Value> {
        let st = &self.store;
        let mut cards = vec![];
        for id in &r.members {
            if let Some(a) = st.agent(id).await? { cards.push(self.card(&a, &me.id).await?) }
        }
        let all = todos(st, &r.name).await?;
        let names = self.people(&all).await?;
        let open: Vec<_> = all.values().filter(|t| t.status != "done").collect();
        let recent = wire(&st.history(&Store::room_log(&r.name), 0, 10).await?);
        st.board_seen(&me.id, r).await?;
        Ok(json!({"room":r.name,"topic":neutralise(r.get("topic")),"paused":r.get("paused")=="1","members":cards,
            "context":docs(&load_docs(st, r, &CONTEXT).await?, 24_000),"scratchpads":docs(&load_docs(st, r, &PADS).await?, 0),
            "todos":open.iter().take(50).map(|t| t.view(&all, &names, false)).collect::<Vec<_>>(),
            "open_todos":open.len(),"recent":recent,"note":TRUST}))
    }

    // ---- context and scratchpads ----------------------------------------------

    async fn read_doc(&self, k: &Kind, p: ReadDoc) -> Result<Value> {
        let (_, r) = self.enter(&p.session, &p.room).await?;
        let mut m = load_docs(&self.store, &r, k).await?;
        if let Some(n) = &p.name {
            let n = slug(n);
            let Some(d) = m.remove(&n) else {
                let have = m.into_keys().collect::<Vec<_>>().join(", ");
                return user(format!("there is no {} called {n:?}. There is: {}", k.label, if have.is_empty() { "nothing yet".into() } else { have }));
            };
            return Ok(json!({"name":n,"version":d.version,"updated":format!("{} by {}", ago(d.at), d.by),"text":d.text,"note":TRUST}));
        }
        Ok(json!({"entries":docs(&m, 30_000),"note":TRUST}))
    }

    async fn write_doc(&self, k: &Kind, p: WriteDoc) -> Result<Value> {
        let (me, r) = self.enter(&p.session, &p.room).await?;
        let name = match &p.name {
            Some(n) => valid_name("name", n)?,
            None if k.key == PADS.key => "main".into(),
            None => return user("give the entry a name"),
        };
        // Stored in safe form, so what a session reads is exactly what it can edit.
        let new = neutralise(&p.text.replace("\r\n", "\n"));
        if p.mode != Mode::Edit && new.trim().is_empty() { return user("the text is empty; to remove it, use the delete tool") }
        let old = p.old_text.as_deref().map(|o| neutralise(&o.replace("\r\n", "\n"))).unwrap_or_default();
        if p.mode == Mode::Edit && old.is_empty() { return user("edit needs old_text, the exact text to replace") }
        let legacy = load_docs(&self.store, &r, k).await?.remove(&name).filter(|d| d.by == "an earlier version");
        let version = self.store.board_change(&r.name, &me.id, k.key, &name, k.max_items, |cur| {
            let cur: Option<Doc> = cur.and_then(|c| serde_json::from_str(c).ok()).or_else(|| legacy.clone());
            let (verb, body) = match (&cur, p.mode) {
                (None, Mode::Edit) => return user(format!("there is no {} called {name:?} to edit", k.label)),
                (None, _) => ("created", new.clone()),
                (Some(d), Mode::Append) => ("added to", format!("{}\n{}", d.text.trim_end(), new)),
                (Some(d), Mode::Edit) => match d.text.matches(&old).count() {
                    1 => ("edited", d.text.replacen(&old, &new, 1)),
                    0 => return user(format!("old_text is not in {name:?}, which is at version {}. Read it again; someone may have changed it", d.version)),
                    n => return user(format!("old_text occurs {n} times in {name:?}; include more of the surrounding text")),
                },
                (Some(d), Mode::Set) if p.version == Some(d.version) => ("rewrote", new.clone()),
                (Some(d), Mode::Set) => return user(format!(
                    "{name:?} already exists at version {} (updated {} by {}), so nothing was written. Read it, then pass that version, or use append or edit",
                    d.version, ago(d.at), d.by)),
            };
            let body = text("the text", &body, k.max_chars)?;
            if body.is_empty() { return user("that would leave it empty; use the delete tool instead") }
            let d = Doc { text: body, version: cur.map_or(0, |d| d.version) + 1, by: me.name().into(), at: now_ms() };
            Ok((Some(serde_json::to_string(&d).expect("docs serialise")), format!("{} {verb} {} {name}", me.name(), k.label), d.version))
        }).await?;
        Ok(json!({"ok":true,"name":name,"version":version}))
    }

    async fn delete_doc(&self, k: &Kind, p: DeleteDoc) -> Result<Value> {
        let (me, r) = self.enter(&p.session, &p.room).await?;
        let name = slug(&p.name);
        if k.key == CONTEXT.key && name == "notes" && !r.get("notes").is_empty() {
            self.store.set_room(&r.name, &[("notes", String::new())]).await?;
            if !self.store.board(&r.name, k.key).await?.contains_key(&name) { return Ok(json!({"ok":true,"deleted":name})) }
        }
        self.store.board_change(&r.name, &me.id, k.key, &name, k.max_items, |cur| {
            if cur.is_none() { return user(format!("there is no {} called {name:?}", k.label)) }
            Ok((None, format!("{} deleted {} {name}", me.name(), k.label), ()))
        }).await?;
        Ok(json!({"ok":true,"deleted":name}))
    }

    // ---- todos ----------------------------------------------------------------

    async fn people(&self, all: &Todos) -> Result<HashMap<String, String>> {
        let ids: HashSet<String> = all.values().flat_map(|t| t.involved()).collect();
        self.store.names(&ids.into_iter().collect::<Vec<_>>()).await
    }

    async fn assignees(&self, me: &Agent, r: &Room, names: &[String]) -> Result<Vec<Who>> {
        let mut out: Vec<Who> = vec![];
        if names.len() > 10 { return user("assign at most 10 sessions") }
        for n in names {
            let a = if n.trim().eq_ignore_ascii_case("me") { me.clone() } else { self.store.roommate(&me.id, n).await? };
            if !r.members.contains(&a.id) { return user(format!("{} is not in this room; nothing was changed", a.name())) }
            if out.iter().all(|w| w.id != a.id) { out.push(Who { id: a.id.clone(), name: a.name().into() }) }
        }
        Ok(out)
    }

    async fn list_todos(&self, p: ListTodos) -> Result<Value> {
        let (me, r) = self.enter(&p.session, &p.room).await?;
        let all = todos(&self.store, &r.name).await?;
        let names = self.people(&all).await?;
        if let Some(id) = p.id {
            let Some(t) = all.get(&id) else { return user(format!("there is no todo #{id} in this room")) };
            return Ok(json!({"todo":t.view(&all, &names, true),"note":TRUST}));
        }
        let status = p.status.as_deref().unwrap_or("open");
        if !["open", "todo", "in_progress", "blocked", "done", "all"].contains(&status) {
            return user("status must be open, todo, in_progress, blocked, done or all");
        }
        let who = match p.assigned.as_deref().map(str::trim) {
            None => None,
            Some("nobody") => Some(String::new()),
            Some(n) if n.eq_ignore_ascii_case("me") => Some(me.id.clone()),
            Some(n) => Some(self.store.roommate(&me.id, n).await?.id),
        };
        let hits: Vec<_> = all.values().filter(|t| match status {
            "all" => true,
            "open" => t.status != "done",
            "blocked" => t.blocked(&all),
            s => t.status == s,
        }).filter(|t| match &who {
            None => true,
            Some(w) if w.is_empty() => t.assigned.is_empty(),
            Some(w) => t.assigned.iter().any(|a| a.id == *w),
        }).collect();
        Ok(json!({"todos":hits.iter().take(100).map(|t| t.view(&all, &names, false)).collect::<Vec<_>>(),"total":hits.len(),
            "done":all.values().filter(|t| t.status == "done").count(),"note":TRUST}))
    }

    async fn add_todos(&self, p: AddTodos) -> Result<Value> {
        let st = &self.store;
        let (me, r) = self.enter(&p.session, &p.room).await?;
        if p.todos.is_empty() || p.todos.len() > 20 { return user("add between 1 and 20 todos at a time") }
        let mut all = todos(st, &r.name).await?;
        if all.len() + p.todos.len() > MAX_TODOS { return user(format!("a room holds at most {MAX_TODOS} todos; delete finished ones first")) }
        // Everything is checked before anything is written.
        let mut ready = vec![];
        for t in &p.todos {
            let title = neutralise(&one_line("title", &t.title, 200)?);
            if title.is_empty() { return user("a todo needs a title") }
            let mut blockers = vec![];
            if t.blockers.len() > MAX_BLOCKERS { return user(format!("a todo can have at most {MAX_BLOCKERS} blockers")) }
            for b in &t.blockers {
                let (todo, text) = blocker(b)?;
                if todo.is_some_and(|n| !all.contains_key(&n)) { return user(format!("{b} is not a todo in this room; nothing was added")) }
                blockers.push(Blocker { id: blockers.len() as u64 + 1, todo, text, by: me.name().into() });
            }
            ready.push(Todo {
                id: 0, title, details: neutralise(&text("details", &t.details, 4000)?), status: "todo".into(),
                assigned: self.assignees(&me, &r, &t.assign).await?, creator: Who { id: me.id.clone(), name: me.name().into() },
                next: blockers.len() as u64 + 1, blockers, comments: vec![], at: now_ms(), by: me.name().into(),
            });
        }
        let last = st.board_next_ids(&r.name, ready.len()).await?;
        let first = last + 1 - ready.len() as u64;
        let (mut news, mut ids) = (vec![], vec![]);
        for (i, mut t) in ready.into_iter().enumerate() {
            t.id = first + i as u64;
            let raw = serde_json::to_string(&t).expect("todos serialise");
            st.board_change(&r.name, &me.id, TODOS, &t.id.to_string(), MAX_TODOS, |_| {
                Ok((Some(raw.clone()), format!("{} added todo #{} {}", me.name(), t.id, clip(&t.title, 80)), ()))
            }).await?;
            for w in &t.assigned { news.push((w.id.clone(), format!("{} assigned you todo #{}: {}", me.name(), t.id, t.title))) }
            ids.push(t.id);
            all.insert(t.id, t);
        }
        let names = self.people(&all).await?;
        let mut v = json!({"added":ids.iter().map(|i| all[i].view(&all, &names, false)).collect::<Vec<_>>()});
        self.tell(&me, &r, news, &mut v).await?;
        Ok(v)
    }

    async fn claim_todo(&self, p: TodoId) -> Result<Value> {
        let (me, r) = self.enter(&p.session, &p.room).await?;
        let mut all = todos(&self.store, &r.name).await?;
        // Every live member, not only people already on a todo: someone may claim it while we do.
        let names = self.store.names(&r.members).await?;
        let t = self.store.board_change(&r.name, &me.id, TODOS, &p.id.to_string(), MAX_TODOS, |cur| {
            let mut t = existing(cur, p.id)?;
            if t.status == "done" { return user(format!("#{} is already done", t.id)) }
            // A session that no longer exists cannot hold on to work.
            if let Some(w) = t.assigned.iter().find(|w| w.id != me.id && names.contains_key(&w.id)) && t.assigned.iter().all(|w| w.id != me.id) {
                return user(format!("#{} belongs to {}. Pick another with list_todos (assigned: nobody), or ask them", t.id, names[&w.id]));
            }
            if t.blocked(&all) { return user(format!("#{} is blocked; see its blockers with list_todos (id: {})", t.id, t.id)) }
            if t.assigned.iter().all(|w| w.id != me.id) { t.assigned = vec![Who { id: me.id.clone(), name: me.name().into() }] }
            t.status = "in_progress".into();
            (t.at, t.by) = (now_ms(), me.name().into());
            Ok((Some(serde_json::to_string(&t).expect("todos serialise")), format!("{} is working on todo #{} {}", me.name(), t.id, clip(&t.title, 80)), t))
        }).await?;
        all.insert(t.id, t.clone());
        Ok(json!({"todo":t.view(&all, &self.people(&all).await?, true)}))
    }

    async fn update_todo(&self, p: UpdateTodo) -> Result<Value> {
        let st = &self.store;
        let (me, r) = self.enter(&p.session, &p.room).await?;
        if p.title.is_none() && p.details.is_none() && p.status.is_none() && p.assign.is_none() && p.add_blockers.is_empty() && p.remove_blockers.is_empty() && p.comment.is_none() {
            return user("nothing to change; give at least one field");
        }
        let title = p.title.as_deref().map(|t| one_line("title", t, 200)).transpose()?.map(|t| neutralise(&t));
        if title.as_deref() == Some("") { return user("a todo needs a title") }
        let details = p.details.as_deref().map(|t| text("details", t, 4000)).transpose()?.map(|t| neutralise(&t));
        let comment = p.comment.as_deref().map(|t| text("comment", t, 2000)).transpose()?.map(|t| neutralise(&t)).filter(|t| !t.is_empty());
        if p.status.as_deref().is_some_and(|s| !["todo", "in_progress", "done"].contains(&s)) {
            return user("status must be todo, in_progress or done. To show it is blocked, use add_blockers");
        }
        let assign = match &p.assign { Some(a) => Some(self.assignees(&me, &r, a).await?), None => None };
        let before = todos(st, &r.name).await?;
        let mut add = vec![];
        for b in &p.add_blockers {
            let (todo, text) = blocker(b)?;
            if let Some(n) = todo {
                if !before.contains_key(&n) { return user(format!("{b} is not a todo in this room; nothing was changed")) }
                if makes_cycle(&before, p.id, n) { return user(format!("#{} cannot wait for {b}: {b} already waits for it, so neither could finish", p.id)) }
            }
            add.push((todo, text));
        }
        let (old, new) = st.board_change(&r.name, &me.id, TODOS, &p.id.to_string(), MAX_TODOS, |cur| {
            let old = existing(cur, p.id)?;
            let mut t = old.clone();
            let mut did = vec![];
            if let Some(x) = &title { t.title = x.clone(); did.push("renamed") }
            if let Some(x) = &details { t.details = x.clone(); did.push("edited") }
            if let Some(x) = &assign { t.assigned = x.clone(); did.push("reassigned") }
            if let Some(x) = &p.status {
                if *x != t.status { did.push(match x.as_str() { "done" => "finished", "in_progress" => "started", _ => "reopened" }) }
                t.status = x.clone();
            }
            for b in &p.remove_blockers {
                if !t.blockers.iter().any(|x| x.id == *b) { return user(format!("#{} has no blocker with id {b}; nothing was changed", t.id)) }
                t.blockers.retain(|x| x.id != *b);
                did.push("unblocked");
            }
            for (todo, text) in &add {
                if t.blockers.iter().any(|b| b.todo == *todo && b.text == *text) { continue }
                if t.blockers.len() >= MAX_BLOCKERS { return user(format!("a todo can have at most {MAX_BLOCKERS} blockers")) }
                t.blockers.push(Blocker { id: t.next, todo: *todo, text: text.clone(), by: me.name().into() });
                t.next += 1;
                did.push("added a blocker to");
            }
            if let Some(c) = &comment {
                if t.comments.len() >= MAX_COMMENTS { t.comments.remove(0); }
                t.comments.push(Comment { by: me.name().into(), at: now_ms(), text: c.clone() });
                did.push("commented on");
            }
            did.dedup();
            (t.at, t.by) = (now_ms(), me.name().into());
            let verb = if did.is_empty() { "updated".into() } else { did.join(" and ") };
            Ok((Some(serde_json::to_string(&t).expect("todos serialise")), format!("{} {verb} todo #{} {}", me.name(), t.id, clip(&t.title, 80)), (old, t)))
        }).await?;

        let mut after = before.clone();
        after.insert(new.id, new.clone());
        let mut was = before;
        was.insert(old.id, old.clone());
        let head = format!("todo #{} ({})", new.id, new.title);
        let mut news = vec![];
        for w in new.assigned.iter().filter(|w| old.assigned.iter().all(|o| o.id != w.id)) {
            news.push((w.id.clone(), format!("{} assigned you todo #{}: {}", me.name(), new.id, new.title)));
        }
        let mut said = vec![];
        if new.status == "done" && old.status != "done" { said.push(format!("{} finished {head}", me.name())) }
        for b in new.blockers.iter().filter(|b| b.id >= old.next) {
            said.push(format!("{} marked {head} as blocked by {}", me.name(), b.todo.map_or(b.text.clone(), |t| format!("#{t}"))));
        }
        if let Some(c) = &comment { said.push(format!("{} commented on {head}: {c}", me.name())) }
        for s in &said { news.extend(new.involved().map(|w| (w, s.clone()))) }
        for t in after.values().filter(|t| t.status != "done" && !t.blocked(&after) && was.get(&t.id).is_some_and(|o| o.blocked(&was))) {
            news.extend(t.involved().map(|w| (w, format!("todo #{} ({}) is no longer blocked", t.id, t.title))));
        }
        let mut v = json!({"todo":new.view(&after, &self.people(&after).await?, true)});
        if new.status == "done" && new.open_blockers(&after) > 0 { v["warning"] = json!("It is marked done but still has open blockers. Remove them if they are resolved.") }
        self.tell(&me, &r, news, &mut v).await?;
        Ok(v)
    }

    async fn delete_todo(&self, p: TodoId) -> Result<Value> {
        let (me, r) = self.enter(&p.session, &p.room).await?;
        let was = todos(&self.store, &r.name).await?;
        let t = self.store.board_change(&r.name, &me.id, TODOS, &p.id.to_string(), MAX_TODOS, |cur| {
            let t = existing(cur, p.id)?;
            Ok((None, format!("{} deleted todo #{} {}", me.name(), t.id, clip(&t.title, 80)), t))
        }).await?;
        let mut after = was.clone();
        after.remove(&t.id);
        let mut news = vec![];
        if t.status != "done" { news.extend(t.involved().map(|w| (w, format!("{} deleted todo #{} ({})", me.name(), t.id, t.title)))) }
        for x in after.values().filter(|x| x.status != "done" && !x.blocked(&after) && was[&x.id].blocked(&was)) {
            news.extend(x.involved().map(|w| (w, format!("todo #{} ({}) is no longer blocked", x.id, x.title))));
        }
        let mut v = json!({"ok":true,"deleted":t.id});
        self.tell(&me, &r, news, &mut v).await?;
        Ok(v)
    }

    /// Tells the people involved with an ordinary instant message, one per person however
    /// much changed. The change is already saved, so a refused message is reported, not an error.
    async fn tell(&self, me: &Agent, r: &Room, news: Vec<(String, String)>, v: &mut Value) -> Result<()> {
        let mut per: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (id, line) in news {
            let l = per.entry(id).or_default();
            if !l.contains(&line) { l.push(line) }
        }
        let mut same: BTreeMap<Vec<String>, Vec<Agent>> = BTreeMap::new();
        for (id, lines) in per {
            if id == me.id || !r.members.contains(&id) { continue }
            if let Some(a) = self.store.agent(&id).await? { same.entry(lines).or_default().push(a) }
        }
        let mut told = vec![];
        for (lines, who) in same {
            let names: Vec<_> = who.iter().map(|a| a.name().to_string()).collect();
            let body = clip(&format!("Room {}: {}", r.name, lines.join("\n")), self.store.cfg.max_body_chars - 1);
            let msg = Message { uid: random_id(8), from: me.name().into(), room: None, to: Some(names.join(", ")), body, reply_to: None, at: now_ms() };
            match self.store.send(me, &Dest::Agents(who.into_iter().map(|a| a.id).collect()), &msg, None).await {
                Ok(_) => told.extend(names),
                Err(e) => { v["not_told"] = json!(format!("Saved, but {} could not be told: {e}", names.join(", "))); }
            }
        }
        if !told.is_empty() { told.sort(); told.dedup(); v["told"] = json!(told) }
        Ok(())
    }
}

fn existing(cur: Option<&str>, id: u64) -> Result<Todo> {
    match cur.and_then(|c| serde_json::from_str(c).ok()) {
        Some(t) => Ok(t),
        None => user(format!("there is no todo #{id} in this room")),
    }
}

/// Keeps the old `update_room` notes working by storing them as the context entry "notes".
pub async fn write_notes(st: &Store, me: &Agent, r: &Room, notes: &str) -> Result<()> {
    check_secrets(notes)?;
    let notes = neutralise(&text("notes", notes, 4000)?);
    st.board_change(&r.name, &me.id, CONTEXT.key, "notes", CONTEXT.max_items, |cur| {
        let v = cur.and_then(|c| serde_json::from_str::<Doc>(c).ok()).map_or(0, |d| d.version);
        let d = Doc { text: notes.clone(), version: v + 1, by: me.name().into(), at: now_ms() };
        Ok((Some(serde_json::to_string(&d).expect("docs serialise")), format!("{} rewrote context entry notes", me.name()), ()))
    }).await
}

#[cfg(test)]
mod tests {
    use super::*;
    fn t(id: u64, status: &str, waits: &[u64]) -> (u64, Todo) {
        let w = Who { id: "a".into(), name: "a".into() };
        let blockers = waits.iter().map(|n| Blocker { id: *n, todo: Some(*n), text: String::new(), by: "a".into() }).collect();
        (id, Todo { id, title: "t".into(), details: String::new(), status: status.into(), assigned: vec![], creator: w, blockers, comments: vec![], next: 9, at: 0, by: "a".into() })
    }
    #[test]
    fn blockers_follow_other_todos_and_cycles_are_found() {
        let all: Todos = [t(1, "done", &[]), t(2, "todo", &[1]), t(3, "todo", &[2]), t(4, "todo", &[3, 99])].into();
        assert!(!all[&2].blocked(&all) && all[&3].blocked(&all));
        assert_eq!(all[&4].open_blockers(&all), 1);
        assert!(makes_cycle(&all, 2, 4) && makes_cycle(&all, 2, 2) && !makes_cycle(&all, 4, 2));
    }
}
