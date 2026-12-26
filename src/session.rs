use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const DEFAULT_SESSION: &str = "main";
pub const DEFAULT_HARNESS: &str = "omp";
pub const DEFAULT_MEMORY: &str = "main";

fn default_memory() -> String {
    DEFAULT_MEMORY.to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub name: String,
    pub cwd: String,
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default = "default_memory")]
    pub memory: String,
    #[serde(default)]
    pub resume_ids: BTreeMap<String, String>,
    #[serde(default)]
    pub updated_at: u64,
}

impl Session {
    pub fn new(name: &str, cwd: &str, harness: &str, memory: &str) -> Self {
        Self {
            name: name.to_owned(),
            cwd: cwd.to_owned(),
            harness: harness.to_owned(),
            model: None,
            memory: memory.to_owned(),
            resume_ids: BTreeMap::new(),
            updated_at: now_unix(),
        }
    }

    pub fn exists(name: &str) -> bool {
        session_path(name).is_file()
    }

    pub fn cloned_as(&self, new_name: &str) -> Self {
        let mut next = self.clone();
        next.name = new_name.to_owned();
        next.updated_at = now_unix();
        next
    }

    pub fn resume_id(&self, harness: &str) -> Option<&str> {
        let id = self.resume_ids.get(harness).map(String::as_str)?;
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return None;
        }
        if harness == "omp" && !Path::new(trimmed).is_file() {
            return None;
        }
        Some(trimmed)
    }

    pub fn set_resume_id(&mut self, harness: &str, id: &str) -> bool {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return false;
        }
        if self.resume_ids.get(harness).map(String::as_str) == Some(trimmed) {
            return false;
        }
        self.resume_ids
            .insert(harness.to_owned(), trimmed.to_owned());
        self.updated_at = now_unix();
        true
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn state_dir() -> PathBuf {
    if let Ok(dir) = env::var("D2_STATE_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Ok(xdg) = env::var("XDG_STATE_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("d2");
    }
    if let Ok(home) = env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".local/state/d2");
    }
    PathBuf::from("/tmp/d2")
}

pub fn sessions_dir() -> PathBuf {
    state_dir().join("sessions")
}

pub fn run_dir() -> PathBuf {
    state_dir().join("run")
}

pub fn validate_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("session name cannot be empty".to_owned());
    }
    if trimmed.len() > 64 {
        return Err("session name is too long (max 64 chars)".to_owned());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        || trimmed.starts_with('.')
    {
        return Err(format!(
            "invalid session name '{trimmed}' (use letters, digits, '-', '_', '.')"
        ));
    }
    Ok(trimmed.to_owned())
}

pub fn session_path(name: &str) -> PathBuf {
    sessions_dir().join(format!("{name}.json"))
}

pub fn socket_path(name: &str) -> PathBuf {
    run_dir().join(format!("{name}.sock"))
}

pub fn load(name: &str) -> Result<Option<Session>, String> {
    let path = session_path(name);
    if !path.exists() {
        return Ok(None);
    }
    let raw =
        fs::read_to_string(&path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let sess = serde_json::from_str::<Session>(&raw)
        .map_err(|e| format!("invalid session JSON in {}: {e}", path.display()))?;
    Ok(Some(sess))
}

pub fn save(sess: &Session) -> Result<PathBuf, String> {
    let dir = sessions_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    let path = session_path(&sess.name);
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let body = serde_json::to_string_pretty(sess)
        .map_err(|e| format!("failed to serialize session: {e}"))?;
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("failed to open {}: {e}", tmp.display()))?;
    f.write_all(body.as_bytes())
        .and_then(|()| f.write_all(b"\n"))
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    fs::rename(&tmp, &path).map_err(|e| {
        format!(
            "failed to rename {} -> {}: {e}",
            tmp.display(),
            path.display()
        )
    })?;
    Ok(path)
}

pub fn delete(name: &str) -> Result<bool, String> {
    let path = session_path(name);
    if !path.exists() {
        return Ok(false);
    }
    fs::remove_file(&path).map_err(|e| format!("failed to delete {}: {e}", path.display()))?;
    Ok(true)
}

pub fn list() -> Result<Vec<Session>, String> {
    let dir = sessions_dir();
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let entries =
        fs::read_dir(&dir).map_err(|e| format!("failed to read {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&p)
            && let Ok(sess) = serde_json::from_str::<Session>(&raw)
        {
            out.push(sess);
        }
    }
    out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.name.cmp(&b.name)));
    Ok(out)
}

pub fn is_live(name: &str) -> bool {
    let sock = socket_path(name);
    if !sock.exists() {
        return false;
    }
    if UnixStream::connect(&sock).is_ok() {
        return true;
    }
    let _ = fs::remove_file(&sock);
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_session_names() {
        assert_eq!(validate_name("main").unwrap(), "main");
        assert_eq!(validate_name("bob-1_x.2").unwrap(), "bob-1_x.2");
        assert!(validate_name("").is_err());
        assert!(validate_name("../etc").is_err());
        assert!(validate_name(".hidden").is_err());
        assert!(validate_name("has space").is_err());
    }

    #[test]
    fn session_resume_id_checks_omp_file_existence() {
        let mut s = Session::new("main", "/tmp", "omp", "main");
        s.set_resume_id("claude", "abc-123");
        s.set_resume_id("omp", "/nonexistent/omp-session.jsonl");
        assert_eq!(s.resume_id("claude"), Some("abc-123"));
        assert_eq!(s.resume_id("omp"), None);
    }
}
