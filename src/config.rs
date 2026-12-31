use std::str::FromStr;

/// All limits can be changed with environment variables; the defaults suit a
/// handful of sessions and are deliberately conservative about waking Claude.
#[derive(Clone, Debug)]
pub struct Config {
    pub bind: String,
    pub redis_url: String,
    /// PEM file of a private certificate authority, for rediss:// servers that use one.
    pub redis_ca_file: String,
    /// Address people use to reach this server; put into the invitation text.
    pub public_url: String,
    /// Messages one session may send per minute.
    pub per_minute: u64,
    /// Messages one session may send without a person typing (loop guard).
    pub max_unattended: u64,
    pub inbox_cap: u64,
    pub log_cap: u64,
    pub max_body_chars: usize,
    pub max_rooms: u64,
    pub max_members: u64,
    /// Anyone may connect, so new sessions, new rooms and open streams are limited per address.
    pub sessions_per_ip_hour: u64,
    pub rooms_per_ip_hour: u64,
    pub joins_per_ip_hour: u64,
    pub streams_per_ip: usize,
    /// Idle rooms, history and sessions disappear after this many days.
    pub retention_days: u64,
    /// The dashboard at /admin is off while the password is empty.
    pub admin_user: String,
    pub admin_password: String,
    pub admin_sees_messages: bool,
    /// Only people with a personal key may connect.
    pub invite_only: bool,
}

fn var<T: FromStr>(name: &str, default: T) -> anyhow::Result<T> {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => {
            v.trim().parse().map_err(|_| anyhow::anyhow!("{name} has an invalid value: {v:?}"))
        }
        _ => Ok(default),
    }
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let c = Self {
            bind: var("SWITCHBOARD_BIND", "127.0.0.1:8080".to_string())?,
            redis_url: var("REDIS_URL", "redis://127.0.0.1:6379/0".to_string())?,
            redis_ca_file: var("REDIS_CA_FILE", String::new())?,
            public_url: var("PUBLIC_URL", String::new())?.trim_end_matches('/').to_string(),
            per_minute: var("MAX_MESSAGES_PER_MINUTE", 20)?,
            max_unattended: var("MAX_UNATTENDED_MESSAGES", 40)?,
            inbox_cap: var("MAX_INBOX", 200)?,
            log_cap: var("MAX_HISTORY", 1000)?,
            max_body_chars: var("MAX_MESSAGE_CHARS", 6000)?,
            max_rooms: var("MAX_ROOMS", 2000)?,
            max_members: var("MAX_ROOM_MEMBERS", 50)?,
            sessions_per_ip_hour: var("MAX_SESSIONS_PER_IP_HOUR", 60)?,
            rooms_per_ip_hour: var("MAX_ROOMS_PER_IP_HOUR", 20)?,
            joins_per_ip_hour: var("MAX_JOINS_PER_IP_HOUR", 60)?,
            streams_per_ip: var("MAX_STREAMS_PER_IP", 100)?,
            retention_days: var("RETENTION_DAYS", 30)?,
            admin_user: var("ADMIN_USER", "admin".to_string())?,
            admin_password: var("ADMIN_PASSWORD", String::new())?,
            admin_sees_messages: var("ADMIN_SEES_MESSAGES", true)?,
            invite_only: var("INVITE_ONLY", false)?,
        };
        anyhow::ensure!(c.inbox_cap > 0 && c.log_cap > 0 && c.retention_days > 0, "limits must be above zero");
        // Hook text is capped at 10,000 characters by Claude Code; one message must always fit.
        anyhow::ensure!(
            (1..=8000).contains(&c.max_body_chars),
            "MAX_MESSAGE_CHARS must be between 1 and 8000"
        );
        anyhow::ensure!(
            c.admin_password.is_empty() || c.admin_password.len() >= 12,
            "ADMIN_PASSWORD must have at least 12 characters"
        );
        anyhow::ensure!(!c.invite_only || !c.admin_password.is_empty(), "INVITE_ONLY needs ADMIN_PASSWORD, because keys are made in the dashboard");
        anyhow::ensure!(
            c.public_url.is_empty() || c.public_url.starts_with("https://") || c.public_url.starts_with("http://"),
            "PUBLIC_URL must start with https:// or http://"
        );
        Ok(c)
    }
    pub fn ttl(&self) -> u64 {
        self.retention_days * 86_400
    }
}
