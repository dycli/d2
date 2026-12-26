use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::session::{self, Session};

const MAX_TURNS: usize = 6;
const MAX_CHARS: usize = 3200;

/// Builds a compact, optional delta handoff when switching from `prev_harness`
/// to `next_harness` inside the same `d2` profile.
pub fn build_handoff(
    sess: &Session,
    prev_harness: &str,
    next_harness: &str,
) -> Option<(PathBuf, String)> {
    if prev_harness == next_harness {
        return None;
    }
    build_handoff_inner(sess, prev_harness, next_harness, "switched")
}

/// Builds a compact clean-slate rollover handoff for `/d2 roll` (same harness,
/// fresh transcript) combining live `stoa` pointer state + recent turns.
pub fn build_rollover(sess: &Session) -> Option<(PathBuf, String)> {
    build_handoff_inner(sess, &sess.harness, &sess.harness, "rolled")
}

fn build_handoff_inner(
    sess: &Session,
    prev_harness: &str,
    next_harness: &str,
    verb: &str,
) -> Option<(PathBuf, String)> {
    let stoa_digest = fetch_stoa_digest(&sess.name);
    let turns = extract_recent_turns(sess, prev_harness);
    if stoa_digest.is_none() && turns.is_empty() {
        return None;
    }

    let mut body = format!(
        "Context handoff for d2 profile '{}' ({} {} -> {}, memory: {}).\n\n",
        sess.name, verb, prev_harness, next_harness, sess.memory
    );
    if let Some(digest) = stoa_digest {
        body.push_str(&digest);
        if !body.ends_with('\n') {
            body.push('\n');
        }
        body.push('\n');
    }
    if !turns.is_empty() {
        body.push_str(&format!("Recent turns from {prev_harness}:\n\n"));
        for (role, text) in turns {
            let entry = format!("- **{role}**: {text}\n");
            if body.len() + entry.len() > MAX_CHARS {
                break;
            }
            body.push_str(&entry);
        }
    }

    let dir = session::state_dir().join("handoff");
    fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("{}.md", sess.name));
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .ok()?;
    f.write_all(body.as_bytes()).ok()?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    Some((path, body))
}

fn fetch_stoa_digest(profile: &str) -> Option<String> {
    let out = Command::new("stoa")
        .args(["handoff", profile])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.contains("0 unswept doorbell(s), 0 active record(s), 0 lease(s)")
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn extract_recent_turns(sess: &Session, prev_harness: &str) -> Vec<(String, String)> {
    let Some(resume_id) = sess.resume_ids.get(prev_harness) else {
        return Vec::new();
    };
    match prev_harness {
        "omp" => {
            let p = Path::new(resume_id);
            if p.is_file() {
                extract_jsonl_turns(p)
            } else {
                Vec::new()
            }
        }
        "claude" => find_claude_jsonl(resume_id)
            .map(|p| extract_jsonl_turns(&p))
            .unwrap_or_default(),
        "codex" => find_codex_jsonl(resume_id)
            .map(|p| extract_jsonl_turns(&p))
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn find_claude_jsonl(session_id: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let base = PathBuf::from(home).join(".claude").join("projects");
    let target = format!("{session_id}.jsonl");
    for entry in fs::read_dir(base).ok()?.flatten() {
        let cand = entry.path().join(&target);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn find_codex_jsonl(session_id: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let base = PathBuf::from(home).join(".codex").join("sessions");
    find_file_containing(&base, session_id, 4)
}

fn find_file_containing(dir: &Path, needle: &str, depth: usize) -> Option<PathBuf> {
    if depth == 0 {
        return None;
    }
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_file_containing(&path, needle, depth - 1) {
                return Some(found);
            }
        } else if let Some(name) = path.file_name().and_then(|s| s.to_str())
            && name.ends_with(".jsonl")
            && name.contains(needle)
        {
            return Some(path);
        }
    }
    None
}

fn extract_jsonl_turns(path: &Path) -> Vec<(String, String)> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut turns: Vec<(String, String)> = Vec::new();
    for line in raw.lines() {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        // Supports omp/claude (`message.{role,content}` or top-level `{role,content}`)
        // and codex (`payload.{role,content}` where `type == "response_item"`).
        let msg = val
            .get("message")
            .or_else(|| val.get("payload"))
            .unwrap_or(&val);
        let Some(role) = msg.get("role").and_then(Value::as_str) else {
            continue;
        };
        if role != "user" && role != "assistant" {
            continue;
        }
        let text = extract_text(msg.get("content"));
        let compact = collapse_whitespace(&text);
        if compact.is_empty()
            || compact.starts_with("# AGENTS.md")
            || compact.starts_with("<INSTRUCTIONS>")
            || compact.starts_with("<environment_context>")
        {
            continue;
        }
        let clipped = if compact.len() > 320 {
            let mut end = 320;
            while !compact.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}…", &compact[..end])
        } else {
            compact
        };
        turns.push((role.to_owned(), clipped));
    }
    if turns.len() > MAX_TURNS {
        turns.drain(..turns.len() - MAX_TURNS);
    }
    turns
}

fn extract_text(content: Option<&Value>) -> String {
    let Some(c) = content else {
        return String::new();
    };
    if let Some(s) = c.as_str() {
        return s.to_owned();
    }
    if let Some(arr) = c.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            let ty = item.get("type").and_then(Value::as_str);
            if matches!(ty, Some("text" | "input_text" | "output_text"))
                && let Some(t) = item.get("text").and_then(Value::as_str)
            {
                parts.push(t);
            }
        }
        return parts.join(" ");
    }
    String::new()
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_omp_claude_and_codex_jsonl_turns() {
        let dir = std::env::temp_dir().join(format!("d2-handoff-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("s.jsonl");
        fs::write(
            &p,
            concat!(
                "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"fix the bug\"}}\n",
                "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Fixed in src/main.rs\"}]}}\n",
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"# AGENTS.md skip me\"}]}}\n",
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"add tests too\"}]}}\n",
                "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Added unit tests\"}]}}\n"
            ),
        )
        .unwrap();
        let turns = extract_jsonl_turns(&p);
        assert_eq!(
            turns,
            vec![
                ("user".to_owned(), "fix the bug".to_owned()),
                ("assistant".to_owned(), "Fixed in src/main.rs".to_owned()),
                ("user".to_owned(), "add tests too".to_owned()),
                ("assistant".to_owned(), "Added unit tests".to_owned()),
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
