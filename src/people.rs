//! Who may use this server. Personal keys are optional on an open server and required on
//! an invite-only one. Everything is kept in memory after start, so checks cost no Redis.

use std::collections::{HashMap, HashSet};

use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::store::{Result, Store, now_ms, random_id, sha, user, valid_name};

const MAX_PEOPLE: usize = 1000;

#[derive(Clone, Serialize, Deserialize)]
pub struct Person {
    pub name: String,
    /// Hash of the key. The key itself is shown once and never stored.
    key: String,
    created: u64,
    #[serde(default)]
    pub blocked: bool,
}

#[derive(Default)]
pub struct People {
    all: HashMap<String, Person>,
    /// Plugin installs that may not connect, by the hash that identifies them.
    installs: HashSet<String>,
}

impl Store {
    pub async fn load_people(&self) -> Result<()> {
        let (rows, installs): (HashMap<String, String>, HashSet<String>) =
            redis::pipe().hgetall("sb:people").smembers("sb:blocked").query_async(&mut self.con().await).await?;
        let mut p = self.people.write().unwrap_or_else(|e| e.into_inner());
        p.all = rows.into_iter().filter_map(|(id, v)| Some((id, serde_json::from_str(&v).ok()?))).collect();
        p.installs = installs;
        Ok(())
    }

    fn people(&self) -> std::sync::RwLockReadGuard<'_, People> {
        self.people.read().unwrap_or_else(|e| e.into_inner())
    }

    /// The person a key belongs to.
    pub fn person_by_key(&self, key: &str) -> Option<String> {
        let h = sha(key);
        self.people().all.iter().find(|(_, p)| p.key == h).map(|(id, _)| id.clone())
    }

    pub fn person_name(&self, id: &str) -> Option<String> {
        self.people().all.get(id).map(|p| p.name.clone())
    }

    /// Err explains to the user why this person or install may not connect.
    pub fn allowed(&self, person: &str, install: &str) -> Result<()> {
        let p = self.people();
        if p.installs.contains(install) || p.all.get(person).is_some_and(|x| x.blocked) {
            return user("the administrator of this Switchboard server has blocked this connection");
        }
        if !person.is_empty() && !p.all.contains_key(person) {
            return user("this personal key is no longer valid. Ask the administrator of this Switchboard server for a new one");
        }
        if person.is_empty() && self.cfg.invite_only {
            return user("this Switchboard server is invite-only. Ask its administrator for a personal key, then run /plugin configure switchboard@switchboard and enter it");
        }
        Ok(())
    }

    pub fn people_list(&self) -> Value {
        let p = self.people();
        let mut v: Vec<_> = p.all.iter().collect();
        v.sort_by(|a, b| a.1.name.cmp(&b.1.name));
        v.into_iter().map(|(id, x)| json!({"id":id,"name":x.name,"created":x.created,"blocked":x.blocked})).collect()
    }
    pub fn blocked_installs(&self) -> Vec<String> {
        self.people().installs.iter().cloned().collect()
    }

    async fn save_person(&self, id: &str, p: Person) -> Result<()> {
        let _: () = self.con().await.hset("sb:people", id, serde_json::to_string(&p).expect("people serialise")).await?;
        self.people.write().unwrap_or_else(|e| e.into_inner()).all.insert(id.into(), p);
        Ok(())
    }

    /// Adds a person, or gives an existing one a new key. Returns the key.
    pub async fn new_key(&self, id: Option<&str>, name: &str) -> Result<String> {
        let key = format!("sbk_{}", random_id(32));
        let (id, person) = match id {
            Some(id) => {
                let Some(p) = self.people().all.get(id).cloned() else { return user("that person no longer exists") };
                (id.to_string(), Person { key: sha(&key), ..p })
            }
            None => {
                let name = valid_name("name", name)?;
                {
                    let p = self.people();
                    if p.all.values().any(|x| x.name == name) { return user(format!("there is already a person called {name}")) }
                    if p.all.len() >= MAX_PEOPLE { return user("this server already has the most people it can hold") }
                }
                (random_id(6), Person { name, key: sha(&key), created: now_ms(), blocked: false })
            }
        };
        self.save_person(&id, person).await?;
        Ok(key)
    }

    pub async fn block_person(&self, id: &str, blocked: bool) -> Result<()> {
        let Some(p) = self.people().all.get(id).cloned() else { return user("that person no longer exists") };
        self.save_person(id, Person { blocked, ..p }).await
    }

    pub async fn delete_person(&self, id: &str) -> Result<()> {
        let _: () = self.con().await.hdel("sb:people", id).await?;
        self.people.write().unwrap_or_else(|e| e.into_inner()).all.remove(id);
        Ok(())
    }

    pub async fn block_install(&self, id: &str, blocked: bool) -> Result<()> {
        // "mcp" is shared by every session that runs without the plugin.
        if id.len() != 24 { return user("sessions without the plugin cannot be blocked one by one; delete the session instead") }
        let mut con = self.con().await;
        let _: () = if blocked { con.sadd("sb:blocked", id).await? } else { con.srem("sb:blocked", id).await? };
        let mut p = self.people.write().unwrap_or_else(|e| e.into_inner());
        if blocked { p.installs.insert(id.into()); } else { p.installs.remove(id); }
        Ok(())
    }
}
