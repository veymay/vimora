use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Optional fixed teacher address (ip:port). Skips LAN discovery.
    pub server: Option<String>,
    /// Optional display name.
    pub name: Option<String>,
    /// Auto-unlock if the teacher is gone for this many seconds (0 = never).
    pub unlock_after_disconnect_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: None,
            name: None,
            unlock_after_disconnect_secs: 120,
        }
    }
}

impl Config {
    pub fn merge_cli(mut self, server: Option<String>, name: Option<String>) -> Self {
        if server.is_some() {
            self.server = server;
        }
        if name.is_some() {
            self.name = name;
        }
        self
    }
}

// ---------------------------------------------------------------------------------------------
// Pairing (public key of the teacher this PC follows). The authoritative copy lives with the
// privileged service; this per-user copy lets the agent pick the right teacher on the network
// and verify it even without the service (dev mode). It only holds a *public* key.

fn pin_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("vimora").join("paired-teacher"))
}

pub fn pin() -> Option<vimora_core::auth::TeacherKey> {
    pin_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| vimora_core::auth::key_from_hex(&s))
}

pub fn save_pin(key: &vimora_core::auth::TeacherKey) {
    if let Some(p) = pin_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(p, vimora_core::auth::to_hex(key));
    }
}

/// Set once an encrypted session with the pinned teacher worked. From then on this PC refuses a
/// plain session with it, so nobody in the middle can strip the encryption off (downgrade).
fn secure_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("vimora").join("secure-teacher"))
}

pub fn secure_seen(key: &vimora_core::auth::TeacherKey) -> bool {
    secure_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| vimora_core::auth::key_from_hex(&s))
        .is_some_and(|k| &k == key)
}

pub fn set_secure_seen(key: &vimora_core::auth::TeacherKey) {
    if let Some(p) = secure_path() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(p, vimora_core::auth::to_hex(key));
    }
}

pub fn forget_pin() -> std::io::Result<()> {
    if let Some(p) = secure_path() {
        let _ = std::fs::remove_file(p);
    }
    match pin_path() {
        Some(p) if p.exists() => std::fs::remove_file(p),
        _ => Ok(()),
    }
}

/// The teacher address that worked last time: tried first on the next start, so the agent
/// reconnects even if LAN broadcasts are blocked or slow.
fn released_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("vimora").join("released"))
}

pub fn set_released(on: bool) {
    if let Some(p) = released_path() {
        if on {
            if let Some(d) = p.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let _ = std::fs::write(p, "1");
        } else {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The addresses the teacher was reached at, newest first (one line each). A teacher computer
/// often has several (cable and Wi-Fi, or a new lease): when its broadcasts do not arrive, any of
/// the recent ones may still answer.
pub fn recent_teachers() -> Vec<String> {
    dirs::config_dir()
        .map(|d| d.join("vimora").join("last-teacher"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// `addr` first, the others behind it (without repeats), four at most.
fn remember(addr: &str, older: &[String]) -> Vec<String> {
    std::iter::once(addr.to_string())
        .chain(older.iter().filter(|a| a.as_str() != addr).cloned())
        .take(4)
        .collect()
}

pub fn save_last_teacher(addr: &str) {
    if let Some(p) = dirs::config_dir().map(|d| d.join("vimora").join("last-teacher")) {
        let old = recent_teachers();
        if old.first().is_some_and(|a| a == addr) {
            return;
        }
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(p, remember(addr, &old).join("\n"));
    }
}

/// System-wide location first (set by the administrator), then the per-user one.
fn candidates() -> Vec<PathBuf> {
    let mut v = Vec::new();
    #[cfg(windows)]
    if let Some(pd) = std::env::var_os("ProgramData") {
        v.push(PathBuf::from(pd).join("Vimora").join("student.json"));
    }
    #[cfg(unix)]
    v.push(PathBuf::from("/etc/vimora/student.json"));
    if let Some(d) = dirs::config_dir() {
        v.push(d.join("vimora").join("student.json"));
    }
    v
}

pub fn load() -> Config {
    for p in candidates() {
        if let Ok(s) = std::fs::read_to_string(&p) {
            match serde_json::from_str(&s) {
                Ok(c) => {
                    tracing::info!("config: {}", p.display());
                    return c;
                }
                Err(e) => tracing::warn!("bad config {}: {e}", p.display()),
            }
        }
    }
    Config::default()
}

pub fn save(cfg: &Config) -> anyhow::Result<PathBuf> {
    let mut last_err = None;
    for p in candidates() {
        if let Some(dir) = p.parent() {
            if std::fs::create_dir_all(dir).is_err() {
                continue;
            }
        }
        match vimora_core::fsutil::write_atomic(&p, serde_json::to_string_pretty(cfg)?.as_bytes()) {
            Ok(()) => return Ok(p),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err
        .map(Into::into)
        .unwrap_or_else(|| anyhow::anyhow!("no writable config location")))
}

#[cfg(test)]
mod teacher_list_tests {
    use super::remember;

    #[test]
    fn newest_first_without_repeats_and_at_most_four() {
        let old: Vec<String> = ["a", "b", "c", "d"].map(String::from).to_vec();
        assert_eq!(remember("c", &old), ["c", "a", "b", "d"]);
        assert_eq!(remember("e", &old), ["e", "a", "b", "c"]);
        assert_eq!(remember("a", &[]), ["a"]);
    }
}
