use std::{collections::HashMap, sync::Mutex};

/// Counts live listener connections per session. Presence is held in memory on
/// purpose: it is exactly as alive as the connections this process holds.
#[derive(Default)]
pub struct Hub(Mutex<HashMap<String, usize>>);

impl Hub {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, usize>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn connected(&self, id: &str) -> bool {
        self.map().contains_key(id)
    }
    pub fn ids(&self) -> Vec<String> {
        self.map().keys().cloned().collect()
    }
    pub fn count(&self, id: &str) -> usize {
        self.map().get(id).copied().unwrap_or(0)
    }
    pub fn enter(&self, id: &str) {
        *self.map().entry(id.into()).or_default() += 1;
    }
    pub fn leave(&self, id: &str) {
        let mut m = self.map();
        if let Some(n) = m.get_mut(id) {
            *n -= 1;
            if *n == 0 {
                m.remove(id);
            }
        }
    }
}

/// Registers presence for as long as it is alive, including when a stream is dropped.
pub struct Seat {
    pub hub: std::sync::Arc<Hub>,
    pub id: Option<String>,
}
impl Seat {
    pub fn sit(&mut self, id: &str) {
        if self.id.as_deref() != Some(id) {
            if let Some(old) = self.id.take() {
                self.hub.leave(&old);
            }
            self.hub.enter(id);
            self.id = Some(id.into());
        }
    }
}
impl Drop for Seat {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.hub.leave(&id);
        }
    }
}
