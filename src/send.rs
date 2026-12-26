use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::session::{self, Session};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendOutcome {
    pub delivery: String,
    pub output: String,
    pub exit_code: i32,
}

/// Sends `prompt` to `profile`.
/// - If `profile` is live (control socket open) and `!force_headless`, injects directly
///   into the live session.
/// - Otherwise runs a headless resumed turn against `<profile>.json`'s active harness,
///   cwd, and acta memory, persisting any new native resume ID back to `<profile>.json`.
pub async fn send_to_profile(
    profile: &str,
    prompt: &str,
    force_headless: bool,
) -> Result<SendOutcome, String> {
    let name = session::validate_name(profile)?;
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return Err("prompt cannot be empty".to_owned());
    }

    if !force_headless
        && let Ok(stream) = UnixStream::connect(session::socket_path(&name)).await
    {
        return send_live(stream, &name, trimmed).await;
    }

    let Some(mut sess) =
        session::load(&name).map_err(|e| format!("failed to load profile '{name}': {e}"))?
    else {
        return Err(format!(
            "profile '{name}' not found (create with `d2 new {name}`)"
        ));
    };

    run_headless(&mut sess, trimmed)
}

async fn send_live(
    mut stream: UnixStream,
    profile: &str,
    prompt: &str,
) -> Result<SendOutcome, String> {
    let req = serde_json::json!({
        "cmd": "send_prompt",
        "text": prompt,
    });
    let payload = req.to_string() + "\n";
    stream
        .write_all(payload.as_bytes())
        .await
        .map_err(|e| format!("failed writing to live profile '{profile}': {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .await
        .map_err(|e| format!("failed reading reply from live profile '{profile}': {e}"))?;

    let resp: Value = serde_json::from_str(line.trim())
        .map_err(|e| format!("invalid reply from live profile '{profile}': {e}"))?;
    let ok = resp.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let msg = resp
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if !ok {
        return Err(if msg.is_empty() {
            format!("live profile '{profile}' rejected send")
        } else {
            msg
        });
    }
    let delivery = if msg.contains("queued") {
        "queued"
    } else {
        "live"
    };
    Ok(SendOutcome {
        delivery: delivery.to_owned(),
        output: msg,
        exit_code: 0,
    })
}

fn run_headless(sess: &mut Session, prompt: &str) -> Result<SendOutcome, String> {
    let harness = sess.harness.clone();
    let resume = sess.resume_id(&harness).map(str::to_owned);
    let cwd = if Path::new(&sess.cwd).is_dir() {
        PathBuf::from(&sess.cwd)
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
    };

    let (prog, args, pending_omp_uuid) =
        build_headless_command(&harness, resume.as_deref(), prompt)?;

    let out = Command::new(&prog)
        .args(&args)
        .current_dir(&cwd)
        .env("D2_SESSION", &sess.name)
        .env("ACTA_MEMORY", &sess.memory)
        .output()
        .map_err(|e| format!("failed to spawn headless '{prog}': {e}"))?;

    let exit_code = out.status.code().unwrap_or(1);
    let stdout_raw = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr_raw = String::from_utf8_lossy(&out.stderr).into_owned();

    let (text, new_sid) = parse_headless_output(&harness, &stdout_raw, &stderr_raw);

    let resolved_sid = if let Some(sid) = new_sid {
        Some(sid)
    } else if harness == "omp" {
        if resume.is_some() {
            resume
        } else if let Some(uuid) = pending_omp_uuid {
            find_omp_session_file_by_uuid(&uuid)
        } else {
            None
        }
    } else {
        None
    };

    if let Some(sid) = resolved_sid
        && sess.set_resume_id(&harness, &sid)
    {
        let _ = session::save(sess);
    }

    if exit_code != 0 {
        return Err(format!(
            "headless '{harness}' exited {exit_code}: {}",
            text.trim()
        ));
    }

    Ok(SendOutcome {
        delivery: "headless".to_owned(),
        output: text,
        exit_code,
    })
}

pub fn build_headless_command(
    harness: &str,
    resume_id: Option<&str>,
    prompt: &str,
) -> Result<(String, Vec<String>, Option<String>), String> {
    match harness {
        "omp" => {
            let mut args = vec!["--auto-approve".to_owned()];
            let mut created_uuid = None;
            if let Some(id) = resume_id {
                args.push("--resume".to_owned());
                args.push(id.to_owned());
            } else {
                let uuid = new_uuid_v4();
                args.push("--session-id".to_owned());
                args.push(uuid.clone());
                created_uuid = Some(uuid);
            }
            args.push("-p".to_owned());
            args.push(prompt.to_owned());
            Ok(("omp".to_owned(), args, created_uuid))
        }
        "claude" => {
            let mut args = vec![
                "-p".to_owned(),
                prompt.to_owned(),
                "--dangerously-skip-permissions".to_owned(),
                "--output-format".to_owned(),
                "json".to_owned(),
            ];
            if let Some(id) = resume_id {
                args.push("--resume".to_owned());
                args.push(id.to_owned());
            }
            Ok(("claude".to_owned(), args, None))
        }
        "agy" => {
            let mut args = vec![
                "--output-format".to_owned(),
                "json".to_owned(),
                "--dangerously-skip-permissions".to_owned(),
            ];
            if let Some(id) = resume_id {
                args.push("--resume".to_owned());
                args.push(id.to_owned());
            }
            args.push("-p".to_owned());
            args.push(prompt.to_owned());
            Ok(("agy".to_owned(), args, None))
        }
        "codex" => {
            let mut args = vec![
                "exec".to_owned(),
                "--dangerously-bypass-approvals-and-sandbox".to_owned(),
            ];
            if let Some(id) = resume_id {
                args.push("resume".to_owned());
                args.push(id.to_owned());
            }
            args.push(prompt.to_owned());
            Ok(("codex".to_owned(), args, None))
        }
        "vibe" => {
            let mut args = Vec::new();
            if let Some(id) = resume_id {
                args.push("--resume".to_owned());
                args.push(id.to_owned());
            }
            args.push("-p".to_owned());
            args.push(prompt.to_owned());
            Ok(("vibe".to_owned(), args, None))
        }
        other => Err(format!("headless send not supported for harness '{other}'")),
    }
}

pub fn parse_headless_output(
    harness: &str,
    stdout_raw: &str,
    stderr_raw: &str,
) -> (String, Option<String>) {
    let out = stdout_raw.trim();
    let err = stderr_raw.trim();
    let fallback = || {
        if !out.is_empty() {
            out.to_owned()
        } else {
            err.to_owned()
        }
    };

    match harness {
        "agy" => {
            for line in out.lines().rev() {
                let ln = line.trim();
                if ln.starts_with('{')
                    && let Ok(val) = serde_json::from_str::<Value>(ln)
                    && (val.get("response").is_some() || val.get("conversation_id").is_some())
                {
                    let sid = val
                        .get("conversation_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let text = val
                        .get("response")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(fallback);
                    return (text, sid);
                }
            }
            (fallback(), None)
        }
        "claude" => {
            if let Ok(val) = serde_json::from_str::<Value>(out) {
                let sid = val
                    .get("session_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let text = val
                    .get("result")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(fallback);
                return (text, sid);
            }
            (fallback(), None)
        }
        _ => (fallback(), None),
    }
}

fn find_omp_session_file_by_uuid(uuid: &str) -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let root = PathBuf::from(home).join(".omp/agent/sessions");
    let entries = fs::read_dir(root).ok()?;
    let needle = format!("{uuid}.jsonl");
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        if let Ok(files) = fs::read_dir(&dir) {
            for f in files.flatten() {
                let name = f.file_name();
                if name.to_string_lossy().ends_with(&needle) {
                    return Some(f.path().to_string_lossy().into_owned());
                }
            }
        }
    }
    None
}

fn new_uuid_v4() -> String {
    let mut b = [0u8; 16];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        let _ = std::io::Read::read_exact(&mut f, &mut b);
    } else {
        let t = session::now_unix();
        b[..8].copy_from_slice(&t.to_le_bytes());
        b[8..12].copy_from_slice(&std::process::id().to_le_bytes());
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13],
        b[14], b[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_headless_commands_with_resume() {
        let (prog, args, uuid) = build_headless_command("omp", Some("/tmp/a.jsonl"), "hi").unwrap();
        assert_eq!(prog, "omp");
        assert_eq!(args, vec!["--auto-approve", "--resume", "/tmp/a.jsonl", "-p", "hi"]);
        assert!(uuid.is_none());

        let (prog, args, uuid) = build_headless_command("omp", None, "hi").unwrap();
        assert_eq!(prog, "omp");
        assert_eq!(args[0], "--auto-approve");
        assert_eq!(args[1], "--session-id");
        assert!(uuid.is_some());

        let (prog, args, _) = build_headless_command("claude", Some("sid-1"), "hi").unwrap();
        assert_eq!(prog, "claude");
        assert!(args.contains(&"--resume".to_owned()));
        assert!(args.contains(&"sid-1".to_owned()));

        let (prog, args, _) = build_headless_command("agy", Some("cid-1"), "hi").unwrap();
        assert_eq!(prog, "agy");
        assert!(args.contains(&"--resume".to_owned()));
        assert!(args.contains(&"cid-1".to_owned()));
    }

    #[test]
    fn parses_agy_and_claude_headless_json() {
        let (text, sid) = parse_headless_output(
            "agy",
            "noise line\n{\"conversation_id\":\"c-42\",\"response\":\"all good\"}\n",
            "",
        );
        assert_eq!(text, "all good");
        assert_eq!(sid.as_deref(), Some("c-42"));

        let (text, sid) = parse_headless_output(
            "claude",
            "{\"session_id\":\"s-99\",\"result\":\"done\"}",
            "",
        );
        assert_eq!(text, "done");
        assert_eq!(sid.as_deref(), Some("s-99"));
    }
}
