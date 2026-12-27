mod cron;
mod handoff;
mod harness;
mod picker;
mod pty;
mod send;
mod session;
mod slash;

use std::collections::VecDeque;
use std::env;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use harness::{Mode, PassiveTap, TapEvent};
use pty::{ChildPty, RawTermGuard, tty_winsize};
use session::{DEFAULT_HARNESS, DEFAULT_MEMORY, DEFAULT_SESSION, Session};
use slash::{SlashCmd, StdinFilter};

struct SocketGuard {
    path: PathBuf,
}

impl SocketGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum CtlReq {
    Switch { harness: String },
    SwitchSession { session: String },
    SendPrompt { text: String },
    Reload,
    Status,
}

#[derive(Debug, Serialize, Deserialize)]
struct CtlResp {
    ok: bool,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
}

struct OpenOpts {
    session: String,
    harness: Option<String>,
    memory: Option<String>,
    cwd: Option<String>,
    mode: Mode,
    fresh: bool,
    force: bool,
    create_new: bool,
    explicit_profile: bool,
    pick: bool,
    ephemeral: bool,
    extra_args: Vec<String>,
}

enum Transition {
    SwitchHarness(String),
    SwitchSession(String),
    CreateAndSwitch {
        name: String,
        harness: Option<String>,
        memory: Option<String>,
    },
    SaveAndAdopt(String),
    SetMemory(String),
    ReloadSelf,
    Rollover,
    RestartFresh,
}

fn print_usage() {
    eprintln!(
        "\
d2 — minimal passthrough profile manager & harness switcher

USAGE:
  d2 [PROFILE] [OPTIONS] [-- EXTRA_HARNESS_ARGS...]
  d2 pick [--acp | --cli]
  d2 new <PROFILE> [-H <HARNESS>] [-m <MEMORY>] [--cwd <DIR>]
  d2 save <PROFILE> [--from <SOURCE>]
  d2 switch [PROFILE] <HARNESS>
  d2 reload [PROFILE | --all]
  d2 send <PROFILE> [--file <PATH> | --stdin] [--headless] [<PROMPT...>]
  d2 cron <ls|add|show|fire|pause|resume|rm|logs|sync> ...
  d2 ls
  d2 reset [PROFILE] [HARNESS]
  d2 rm <PROFILE> [--force]

IN-SESSION SLASH COMMANDS (Tern, Rex, Ghostty, SSH):
  /d2 <harness>          Hot-swap harness (omp, claude, codex, agy, vibe) + handoff
  /d2 <profile>          Switch in-place to an existing profile (keeps current saved)
  /d2 new <profile>      Create a new profile [-H <harness>] [-m <memory>] and open it
  /d2 save <profile>     Bookmark current live session as <profile>
  /d2 mem <memory>       Switch acta memory for this profile (e.g. main, researcher)
  /d2 h <custom>         Hot-swap to a custom harness name
  /d2 reload             Re-exec d2 + resume harness in place (picks up new d2/config)
  /d2 ls | status        List profiles or inspect current profile
  /d2 roll | fresh       Rollover to clean transcript (with handoff) or blank fresh

OPEN OPTIONS:
  -H, --harness <NAME>   Harness override (omp, claude, codex, agy, vibe, or custom)
  -m, --memory <NAME>    acta memory override (default: main)
  --cwd <DIR>            Working directory override
  --acp                  Force Tern ACP/TSP mode
  --cli                  Force plain CLI mode
  --pick, -i             Open the interactive profile picker
  --temp, --adhoc        Start an ephemeral unnamed session (use /d2 save <name> to keep)
  --fresh                Ignore saved resume ID for the active harness on launch
  --force                Take over even if another tab holds the profile socket"
    );
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let first = args.first().map(String::as_str);
    if args.iter().any(|a| a == "-h" || a == "--help")
        && !matches!(first, Some("--" | "cron" | "send"))
    {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let res = match first {
        Some("ls" | "list") => cmd_ls(),
        Some("rm" | "delete") => cmd_rm(&args[1..]),
        Some("reset") => cmd_reset(&args[1..]),
        Some("switch") => cmd_switch(&args[1..]).await,
        Some("reload" | "restart" | "refresh") => cmd_reload(&args[1..]).await,
        Some("save") => cmd_save(&args[1..]),
        Some("send") => cmd_send(&args[1..]).await,
        Some("cron") => cron::cmd_cron(&args[1..]).await,
        Some("pick") => match parse_open_args(&args[1..], false) {
            Ok(mut opts) => {
                opts.pick = true;
                cmd_open(opts).await
            }
            Err(e) => Err(e),
        },
        Some("new") => match parse_open_args(&args[1..], true) {
            Ok(opts) => cmd_open(opts).await,
            Err(e) => Err(e),
        },
        _ => match parse_open_args(&args, false) {
            Ok(opts) => cmd_open(opts).await,
            Err(e) => Err(e),
        },
    };

    match res {
        Ok(code) => ExitCode::from((code & 0xff) as u8),
        Err(e) => {
            eprintln!("d2: {e}");
            ExitCode::FAILURE
        }
    }
}

fn parse_open_args(args: &[String], create_new: bool) -> Result<OpenOpts, String> {
    let mut profile_arg: Option<String> = None;
    let mut harness_opt: Option<String> = None;
    let mut memory_opt: Option<String> = None;
    let mut cwd_opt: Option<String> = None;
    let mut mode = Mode::detect();
    let mut fresh = false;
    let mut force = false;
    let mut pick = false;
    let mut ephemeral = false;
    let mut extra_args = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            extra_args.extend_from_slice(&args[i + 1..]);
            break;
        }
        match a.as_str() {
            "-H" | "--harness" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| format!("missing value after {a}"))?;
                harness_opt = Some(val.clone());
            }
            "-m" | "--memory" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| format!("missing value after {a}"))?;
                session::validate_name(val)?;
                memory_opt = Some(val.clone());
            }
            "--cwd" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "missing value after --cwd".to_owned())?;
                cwd_opt = Some(val.clone());
            }
            "--acp" | "--tern" => mode = Mode::Tern,
            "--cli" => mode = Mode::Cli,
            "--pick" | "-i" => pick = true,
            "--temp" | "--adhoc" => ephemeral = true,
            "--fresh" => fresh = true,
            "--force" => force = true,
            s if s.starts_with('-') => return Err(format!("unknown flag: {s}")),
            s => {
                if profile_arg.is_none() {
                    profile_arg = Some(s.to_owned());
                } else {
                    return Err(format!("unexpected positional argument: {s}"));
                }
            }
        }
        i += 1;
    }

    let explicit_profile = profile_arg.is_some();
    let name = match profile_arg {
        Some(n) => n,
        None if create_new => {
            return Err("usage: d2 new <profile> [-H <harness>] [-m <memory>]".to_owned());
        }
        None => DEFAULT_SESSION.to_owned(),
    };
    session::validate_name(&name)?;

    Ok(OpenOpts {
        session: name,
        harness: harness_opt,
        memory: memory_opt,
        cwd: cwd_opt,
        mode,
        fresh,
        force,
        create_new,
        explicit_profile,
        pick,
        ephemeral,
        extra_args,
    })
}

fn format_missing_profile(name: &str) -> String {
    let existing = existing_profile_names();
    if existing.is_empty() {
        format!("profile '{name}' not found (no profiles yet; create it with: d2 new {name})")
    } else {
        format!(
            "profile '{name}' not found\nexisting profiles: {}\ncreate it with: d2 new {name}",
            existing.join(", ")
        )
    }
}

fn existing_profile_names() -> Vec<String> {
    session::list()
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.name)
        .collect()
}

fn format_sessions_table() -> Result<String, String> {
    let sessions = session::list().map_err(|e| format!("failed to list profiles: {e}"))?;
    if sessions.is_empty() {
        return Ok("no d2 profiles yet — run `d2` (for main) or `d2 new <profile>`".to_owned());
    }
    let mut out = format!(
        "{:<14} {:<9} {:<9} {:<11} {:<18} CWD\n",
        "PROFILE", "STATE", "HARNESS", "MEMORY", "SAVED RESUME"
    );
    for s in sessions {
        let state = if session::is_live(&s.name) {
            "live"
        } else {
            "detached"
        };
        let resumes: Vec<&str> = s.resume_ids.keys().map(String::as_str).collect();
        let resume_str = if resumes.is_empty() {
            "-".to_owned()
        } else {
            resumes.join(",")
        };
        out.push_str(&format!(
            "{:<14} {:<9} {:<9} {:<11} {:<18} {}\n",
            s.name, state, s.harness, s.memory, resume_str, s.cwd
        ));
    }
    Ok(out.trim_end().to_owned())
}

fn cmd_ls() -> Result<i32, String> {
    println!("{}", format_sessions_table()?);
    Ok(0)
}

fn cmd_save(args: &[String]) -> Result<i32, String> {
    let mut target: Option<String> = None;
    let mut from: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--from" => {
                i += 1;
                from = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value after --from".to_owned())?
                        .clone(),
                );
            }
            s if s.starts_with('-') => return Err(format!("unknown flag: {s}")),
            s => {
                if target.is_none() {
                    target = Some(s.to_owned());
                } else {
                    return Err(format!("unexpected argument: {s}"));
                }
            }
        }
        i += 1;
    }

    let target = target.ok_or_else(|| "usage: d2 save <profile> [--from <source>]".to_owned())?;
    session::validate_name(&target)?;
    let source = from
        .or_else(|| env::var("D2_SESSION").ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| DEFAULT_SESSION.to_owned());
    session::validate_name(&source)?;

    let src = session::load(&source)
        .map_err(|e| format!("failed to load '{source}': {e}"))?
        .ok_or_else(|| format_missing_profile(&source))?;
    let saved = src.cloned_as(&target);
    session::save(&saved).map_err(|e| format!("failed to save '{target}': {e}"))?;
    println!(
        "saved profile '{}' (harness={}, memory={}, from '{}')",
        saved.name, saved.harness, saved.memory, source
    );
    Ok(0)
}

fn cmd_rm(args: &[String]) -> Result<i32, String> {
    let mut name: Option<String> = None;
    let mut force = false;
    for a in args {
        match a.as_str() {
            "--force" | "-f" => force = true,
            s if s.starts_with('-') => return Err(format!("unknown flag: {s}")),
            s => {
                if name.is_none() {
                    name = Some(s.to_owned());
                } else {
                    return Err(format!("unexpected argument: {s}"));
                }
            }
        }
    }
    let name = name.ok_or_else(|| "usage: d2 rm <profile> [--force]".to_owned())?;
    session::validate_name(&name)?;
    if session::is_live(&name) && !force {
        return Err(format!(
            "profile '{name}' is currently live (close it first or pass --force)"
        ));
    }
    if session::delete(&name).map_err(|e| format!("failed to remove '{name}': {e}"))? {
        println!("removed profile '{name}'");
        Ok(0)
    } else {
        Err(format_missing_profile(&name))
    }
}

fn cmd_reset(args: &[String]) -> Result<i32, String> {
    let (name, harness_opt) = match args {
        [] => (DEFAULT_SESSION.to_owned(), None),
        [n] => (n.clone(), None),
        [n, h] => (n.clone(), Some(h.as_str())),
        _ => return Err("usage: d2 reset [profile] [harness]".to_owned()),
    };
    session::validate_name(&name)?;
    let mut sess = session::load(&name)
        .map_err(|e| format!("failed to load '{name}': {e}"))?
        .ok_or_else(|| format_missing_profile(&name))?;

    if let Some(h) = harness_opt {
        sess.resume_ids.remove(h);
        println!("cleared saved resume ID for '{name}' ({h})");
    } else {
        sess.resume_ids.clear();
        println!("cleared all saved resume IDs for '{name}'");
    }
    sess.updated_at = session::now_unix();
    session::save(&sess).map_err(|e| format!("failed to save '{name}': {e}"))?;
    Ok(0)
}

async fn cmd_switch(args: &[String]) -> Result<i32, String> {
    let (name, target_harness) = match args {
        [h] => {
            let default_sess = env::var("D2_SESSION")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| DEFAULT_SESSION.to_owned());
            (default_sess, h.clone())
        }
        [n, h] => (n.clone(), h.clone()),
        _ => return Err("usage: d2 switch [profile] <harness>".to_owned()),
    };
    session::validate_name(&name)?;
    if target_harness.trim().is_empty() {
        return Err("harness name cannot be empty".to_owned());
    }

    let sock = session::socket_path(&name);
    if let Ok(stream) = UnixStream::connect(&sock).await {
        let resp = send_ctl_req(
            stream,
            &CtlReq::Switch {
                harness: target_harness.clone(),
            },
        )
        .await?;
        if resp.ok {
            println!("{}", resp.message);
            return Ok(0);
        }
        return Err(resp.message);
    }

    let mut sess = session::load(&name)
        .map_err(|e| format!("failed to load '{name}': {e}"))?
        .ok_or_else(|| format_missing_profile(&name))?;
    if sess.harness != target_harness {
        sess.model = None;
    }
    sess.harness = target_harness.clone();
    sess.updated_at = session::now_unix();
    session::save(&sess).map_err(|e| format!("failed to save '{name}': {e}"))?;
    println!("updated detached profile '{name}' -> harness '{target_harness}'");
    Ok(0)
}

async fn send_ctl_req(mut stream: UnixStream, req: &CtlReq) -> Result<CtlResp, String> {
    let line = serde_json::to_string(req).map_err(|e| e.to_string())? + "\n";
    stream
        .write_all(line.as_bytes())
        .await
        .map_err(|e| format!("control write failed: {e}"))?;
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader
        .read_line(&mut resp_line)
        .await
        .map_err(|e| format!("control read failed: {e}"))?;
    serde_json::from_str(&resp_line).map_err(|e| format!("invalid control response: {e}"))
}

async fn bind_profile_socket(
    name: &str,
    force: bool,
) -> Result<(UnixListener, SocketGuard), String> {
    let sock_path = session::socket_path(name);
    if let Ok(stream) = UnixStream::connect(&sock_path).await {
        if !force {
            let status = send_ctl_req(stream, &CtlReq::Status).await.ok();
            let detail = status
                .map(|r| {
                    format!(
                        " (harness={}, pid={})",
                        r.harness.unwrap_or_else(|| "?".into()),
                        r.pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into())
                    )
                })
                .unwrap_or_default();
            return Err(format!(
                "profile '{name}' is already open in another tab{detail}"
            ));
        }
        let _ = std::fs::remove_file(&sock_path);
    } else if sock_path.exists() {
        let _ = std::fs::remove_file(&sock_path);
    }

    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("failed to create socket dir: {e}"))?;
    }
    let listener = UnixListener::bind(&sock_path)
        .map_err(|e| format!("failed to bind {}: {e}", sock_path.display()))?;
    Ok((listener, SocketGuard::new(sock_path)))
}

async fn cmd_open(mut opts: OpenOpts) -> Result<i32, String> {
    let cwd_now = env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_owned());

    let auto_pick = !opts.explicit_profile
        && !opts.create_new
        && !opts.force
        && !opts.ephemeral
        && session::is_live(&opts.session);

    let mut initial_prompt: Option<String> = None;
    if opts.pick || auto_pick {
        let reason = if auto_pick {
            format!(
                "'{}' is already open in another tab — start an ad-hoc session or pick a profile.",
                opts.session
            )
        } else {
            "Start an ad-hoc session or pick a profile.".to_owned()
        };
        let default_h = opts.harness.as_deref().unwrap_or(DEFAULT_HARNESS);
        let default_m = opts.memory.as_deref().unwrap_or(DEFAULT_MEMORY);
        let default_cwd = opts.cwd.as_deref().unwrap_or(&cwd_now);
        match picker::run_picker(opts.mode, &reason, default_h, default_m, default_cwd)? {
            picker::PickChoice::Profile { name, prompt } => {
                opts.session = name;
                opts.explicit_profile = true;
                opts.ephemeral = false;
                initial_prompt = prompt;
            }
            picker::PickChoice::FocusPane { name: _, pane_id } => {
                let _ = std::process::Command::new("tern")
                    .args(["focus", &pane_id])
                    .status();
                if let Ok(own_pane) = env::var("TERN_PANE")
                    && !own_pane.is_empty()
                    && own_pane != pane_id
                {
                    let _ = std::process::Command::new("tern")
                        .args(["close", &own_pane])
                        .status();
                }
                return Ok(0);
            }
            picker::PickChoice::Adhoc(spec) => {
                opts.ephemeral = true;
                opts.explicit_profile = false;
                opts.harness = Some(spec.harness);
                opts.memory = Some(spec.memory);
                opts.cwd = Some(spec.cwd);
                if let Some(model) = spec.model {
                    opts.extra_args.push("--model".to_owned());
                    opts.extra_args.push(model);
                }
                initial_prompt = spec.prompt;
            }
            picker::PickChoice::Cancel => return Ok(0),
        }
    }

    let mut ephemeral = opts.ephemeral;
    let mut sess = if ephemeral {
        let tmp_name = format!("tmp-{}", std::process::id());
        Session::new(
            &tmp_name,
            opts.cwd.as_deref().unwrap_or(&cwd_now),
            opts.harness.as_deref().unwrap_or(DEFAULT_HARNESS),
            opts.memory.as_deref().unwrap_or(DEFAULT_MEMORY),
        )
    } else if opts.create_new {
        if Session::exists(&opts.session) {
            return Err(format!(
                "profile '{}' already exists (open it with: d2 {})",
                opts.session, opts.session
            ));
        }
        Session::new(
            &opts.session,
            opts.cwd.as_deref().unwrap_or(&cwd_now),
            opts.harness.as_deref().unwrap_or(DEFAULT_HARNESS),
            opts.memory.as_deref().unwrap_or(DEFAULT_MEMORY),
        )
    } else {
        match session::load(&opts.session)
            .map_err(|e| format!("failed to load '{}': {e}", opts.session))?
        {
            Some(mut existing) => {
                if let Some(h) = opts.harness {
                    existing.harness = h;
                }
                if let Some(m) = opts.memory {
                    existing.memory = m;
                }
                if let Some(c) = opts.cwd {
                    existing.cwd = c;
                }
                existing
            }
            None if !opts.explicit_profile && opts.session == DEFAULT_SESSION => Session::new(
                DEFAULT_SESSION,
                opts.cwd.as_deref().unwrap_or(&cwd_now),
                opts.harness.as_deref().unwrap_or(DEFAULT_HARNESS),
                opts.memory.as_deref().unwrap_or(DEFAULT_MEMORY),
            ),
            None => return Err(format_missing_profile(&opts.session)),
        }
    };

    if opts.fresh {
        sess.resume_ids.remove(&sess.harness);
    }
    sess.updated_at = session::now_unix();
    if !ephemeral {
        session::save(&sess).map_err(|e| format!("failed to save '{}': {e}", sess.name))?;
    }

    let (mut listener, mut _sock_guard) = bind_profile_socket(&sess.name, opts.force).await?;
    let _raw_guard = RawTermGuard::enter(std::io::stdin().as_raw_fd());

    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 4096];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stdin_tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut sigwinch =
        signal(SignalKind::window_change()).map_err(|e| format!("SIGWINCH handler failed: {e}"))?;
    let mut sigterm =
        signal(SignalKind::terminate()).map_err(|e| format!("SIGTERM handler failed: {e}"))?;
    let mut sighup =
        signal(SignalKind::hangup()).map_err(|e| format!("SIGHUP handler failed: {e}"))?;

    let mut stdin_filter = StdinFilter::new(opts.mode);
    let mut pending_handoff: Option<(PathBuf, String)> = None;

    loop {
        stdin_filter.reset();
        let resume = sess.resume_id(&sess.harness).map(str::to_owned);
        let handoff_ref = pending_handoff.take();
        let mut launch_extra = opts.extra_args.clone();
        let has_model_flag = launch_extra
            .iter()
            .any(|a| a == "--model" || a.starts_with("--model="));
        if !has_model_flag && let Some(model) = &sess.model {
            launch_extra.push("--model".to_owned());
            launch_extra.push(model.clone());
        }
        let mut queued_initial_prompt: Option<String> = None;
        if let Some(prompt_text) = initial_prompt.take() {
            if opts.mode == Mode::Tern && sess.harness != "omp" {
                // `tern acp` natively accepts `--prompt <text>` on launch.
                launch_extra.push("--prompt".to_owned());
                launch_extra.push(prompt_text);
            } else {
                queued_initial_prompt = Some(prompt_text);
            }
        }
        let (prog, child_args) = harness::build_command(
            &sess.harness,
            opts.mode,
            resume.as_deref(),
            handoff_ref.as_ref().map(|(p, _)| p.as_path()),
            handoff_ref.as_ref().map(|(_, t)| t.as_str()),
            &launch_extra,
        );
        let (rows, cols) = tty_winsize(std::io::stdout().as_raw_fd());
        let cwd_path = PathBuf::from(&sess.cwd);

        let (child, mut pty_reader, mut pty_writer) = ChildPty::spawn(
            &prog,
            &child_args,
            &cwd_path,
            &sess.name,
            &sess.memory,
            rows,
            cols,
        )
        .map_err(|e| format!("failed to launch '{prog}': {e}"))?;

        let (pty_tx, mut pty_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match pty_reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if pty_tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        std::thread::spawn(move || {
            while let Some(chunk) = write_rx.blocking_recv() {
                if pty_writer.write_all(&chunk).is_err() {
                    break;
                }
            }
        });

        let tap = Arc::new(Mutex::new(PassiveTap::default()));
        let mut pending_sends: VecDeque<String> = VecDeque::new();
        if let Some(p) = queued_initial_prompt {
            pending_sends.push_back(p);
        }
        let mut transition: Option<Transition> = None;

        loop {
            tokio::select! {
                chunk = pty_rx.recv() => {
                    match chunk {
                        Some(bytes) => {
                            let mut stdout = std::io::stdout().lock();
                            let _ = stdout.write_all(&bytes);
                            let _ = stdout.flush();
                            drop(stdout);

                            let (events, ready_editor, editor_sync) = {
                                let mut t = tap.lock().unwrap();
                                let evs = t.feed(&bytes);
                                let ed = if pending_sends.is_empty() {
                                    None
                                } else {
                                    t.sendable_editor()
                                        .map(|(sf, id)| (sf.to_owned(), id.to_owned()))
                                };
                                let sync = t.take_editor_sync();
                                (evs, ed, sync)
                            };
                            if let Some(sync) = editor_sync {
                                stdin_filter.sync_editor(sync);
                            }
                            let mut dirty = false;
                            for ev in events {
                                let TapEvent::SessionId { harness: h, id } = ev;
                                if sess.set_resume_id(&h, &id) {
                                    dirty = true;
                                }
                            }
                            if dirty && !ephemeral {
                                let _ = session::save(&sess);
                            }
                            if let Some((sf, id)) = ready_editor
                                && let Some(text) = pending_sends.pop_front()
                            {
                                let _ = write_tx.send(build_tsp_send_frame(&sf, &id, &text));
                            }
                        }
                        None => break,
                    }
                }
                chunk = stdin_rx.recv() => {
                    match chunk {
                        Some(bytes) => {
                            let filtered = stdin_filter.feed(&bytes);
                            if let Some((sf, id, units)) = stdin_filter.observed_editor() {
                                let mut t = tap.lock().unwrap();
                                t.note_editor(sf, id, units);
                            }
                            if !filtered.echo.is_empty() {
                                let mut stdout = std::io::stdout().lock();
                                let _ = stdout.write_all(&filtered.echo);
                                let _ = stdout.flush();
                            }
                            if !filtered.forward.is_empty() {
                                let _ = write_tx.send(filtered.forward);
                            }
                            if let Some(next) = handle_slash_commands(filtered.commands, &sess, opts.mode) {
                                transition = Some(next);
                                terminate_and_drain(&child, &mut pty_rx, &tap, Duration::from_secs(2)).await;
                                break;
                            }
                        }
                        None => {
                            drop(write_tx);
                            let _ = child.terminate_and_wait(Duration::from_secs(2));
                            return Ok(0);
                        }
                    }
                }
                accepted = listener.accept() => {
                    if let Ok((stream, _)) = accepted
                        && let Some(next) = handle_ctl(
                            stream,
                            &sess,
                            opts.mode,
                            &tap,
                            &write_tx,
                            &mut pending_sends,
                        )
                        .await
                    {
                        transition = Some(next);
                        terminate_and_drain(&child, &mut pty_rx, &tap, Duration::from_secs(2)).await;
                        break;
                    }
                }
                _ = sigwinch.recv() => {
                    let (r, c) = tty_winsize(std::io::stdout().as_raw_fd());
                    child.resize(r, c);
                }
                _ = sigterm.recv() => {
                    let code = child.terminate_and_wait(Duration::from_secs(2));
                    return Ok(code);
                }
                _ = sighup.recv() => {
                    let code = child.terminate_and_wait(Duration::from_secs(2));
                    return Ok(code);
                }
            }
        }

        let Some(next) = transition else {
            let code = child.terminate_and_wait(Duration::from_millis(500));
            return Ok(code);
        };

        close_open_surface(&tap, opts.mode);
        drain_stale_stdin(&mut stdin_rx, Duration::from_millis(60)).await;

        match next {
            Transition::SwitchHarness(next_harness) => {
                let prev = sess.harness.clone();
                pending_handoff = handoff::build_handoff(&sess, &prev, &next_harness);
                if prev != next_harness {
                    sess.model = None;
                }
                sess.harness = next_harness;
                sess.updated_at = session::now_unix();
                if !ephemeral {
                    let _ = session::save(&sess);
                }
            }
            Transition::SwitchSession(target_name) => {
                let Some(next_sess) = session::load(&target_name)
                    .map_err(|e| format!("failed to load '{target_name}': {e}"))?
                else {
                    emit_feedback(opts.mode, &format_missing_profile(&target_name));
                    continue;
                };
                if target_name != sess.name {
                    drop(listener);
                    drop(_sock_guard);
                    match bind_profile_socket(&target_name, false).await {
                        Ok((new_l, new_g)) => {
                            listener = new_l;
                            _sock_guard = new_g;
                            sess = next_sess;
                            ephemeral = false;
                        }
                        Err(err) => {
                            emit_feedback(opts.mode, &err);
                            let (old_l, old_g) = bind_profile_socket(&sess.name, true).await?;
                            listener = old_l;
                            _sock_guard = old_g;
                        }
                    }
                }
            }
            Transition::CreateAndSwitch {
                name,
                harness: h_opt,
                memory: m_opt,
            } => {
                let new_sess = Session::new(
                    &name,
                    &sess.cwd,
                    h_opt.as_deref().unwrap_or(&sess.harness),
                    m_opt.as_deref().unwrap_or(&sess.memory),
                );
                session::save(&new_sess).map_err(|e| format!("failed to create '{name}': {e}"))?;
                drop(listener);
                drop(_sock_guard);
                let (new_l, new_g) = bind_profile_socket(&name, false).await?;
                listener = new_l;
                _sock_guard = new_g;
                sess = new_sess;
                ephemeral = false;
            }
            Transition::SaveAndAdopt(target_name) => {
                let saved = sess.cloned_as(&target_name);
                session::save(&saved)
                    .map_err(|e| format!("failed to save '{target_name}': {e}"))?;
                if target_name != sess.name {
                    drop(listener);
                    drop(_sock_guard);
                    match bind_profile_socket(&target_name, false).await {
                        Ok((new_l, new_g)) => {
                            listener = new_l;
                            _sock_guard = new_g;
                            sess = saved;
                            ephemeral = false;
                            emit_feedback(
                                opts.mode,
                                &format!(
                                    "saved and attached to profile '{}' (harness={}, memory={})",
                                    sess.name, sess.harness, sess.memory
                                ),
                            );
                        }
                        Err(err) => {
                            emit_feedback(
                                opts.mode,
                                &format!("saved '{target_name}', kept current socket ({err})"),
                            );
                            let (old_l, old_g) = bind_profile_socket(&sess.name, true).await?;
                            listener = old_l;
                            _sock_guard = old_g;
                        }
                    }
                }
            }
            Transition::SetMemory(mem) => {
                sess.memory = mem;
                sess.updated_at = session::now_unix();
                if !ephemeral {
                    let _ = session::save(&sess);
                }
            }
            Transition::ReloadSelf => {
                sess.updated_at = session::now_unix();
                if !ephemeral {
                    let _ = session::save(&sess);
                }
                drop(listener);
                drop(_sock_guard);
                drop(_raw_guard);
                let bin = resolve_reexec_binary();
                let mut reexec_args = if ephemeral {
                    vec![
                        "--temp".to_owned(),
                        "-H".to_owned(),
                        sess.harness.clone(),
                        "-m".to_owned(),
                        sess.memory.clone(),
                    ]
                } else {
                    vec![sess.name.clone(), "--force".to_owned()]
                };
                match opts.mode {
                    Mode::Tern => reexec_args.push("--acp".to_owned()),
                    Mode::Cli => reexec_args.push("--cli".to_owned()),
                }
                if !opts.extra_args.is_empty() {
                    reexec_args.push("--".to_owned());
                    reexec_args.extend(opts.extra_args.iter().cloned());
                }
                let err = std::process::Command::new(&bin).args(&reexec_args).exec();
                return Err(format!("failed to re-exec '{bin}': {err}"));
            }
            Transition::Rollover => {
                pending_handoff = handoff::build_rollover(&sess);
                sess.resume_ids.remove(&sess.harness);
                sess.updated_at = session::now_unix();
                if !ephemeral {
                    let _ = session::save(&sess);
                }
            }
            Transition::RestartFresh => {
                sess.resume_ids.remove(&sess.harness);
                sess.updated_at = session::now_unix();
                if !ephemeral {
                    let _ = session::save(&sess);
                }
            }
        }
    }
}

fn resolve_reexec_binary() -> String {
    if let Ok(home) = env::var("HOME") {
        let stable = PathBuf::from(home).join(".local/state/tern/remote-bin/d2");
        if stable.exists() {
            return stable.to_string_lossy().into_owned();
        }
    }
    if let Ok(exe) = env::current_exe() {
        let s = exe.to_string_lossy().into_owned();
        let cleaned = s.strip_suffix(" (deleted)").unwrap_or(&s).to_owned();
        if PathBuf::from(&cleaned).exists() {
            return cleaned;
        }
    }
    env::args().next().unwrap_or_else(|| "d2".to_owned())
}

async fn cmd_reload(args: &[String]) -> Result<i32, String> {
    let targets: Vec<String> = match args {
        [flag] if flag == "--all" || flag == "-a" => session::list()
            .map_err(|e| format!("failed listing profiles: {e}"))?
            .into_iter()
            .filter(|s| session::is_live(&s.name))
            .map(|s| s.name)
            .collect(),
        [] => {
            let default_sess = env::var("D2_SESSION")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| DEFAULT_SESSION.to_owned());
            vec![default_sess]
        }
        [name] if !name.starts_with('-') => {
            session::validate_name(name)?;
            vec![name.clone()]
        }
        _ => return Err("usage: d2 reload [profile | --all]".to_owned()),
    };

    if targets.is_empty() {
        println!("no live d2 profiles to reload");
        return Ok(0);
    }

    let mut any_err = false;
    for name in targets {
        let sock = session::socket_path(&name);
        match UnixStream::connect(&sock).await {
            Ok(mut stream) => {
                let req = serde_json::to_string(&CtlReq::Reload).unwrap() + "\n";
                if let Err(e) = stream.write_all(req.as_bytes()).await {
                    eprintln!("d2: failed sending reload to '{name}': {e}");
                    any_err = true;
                    continue;
                }
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                let _ = reader.read_line(&mut line).await;
                if let Ok(resp) = serde_json::from_str::<CtlResp>(&line) {
                    if resp.ok {
                        println!("{}", resp.message);
                    } else {
                        eprintln!("d2: {}", resp.message);
                        any_err = true;
                    }
                } else {
                    println!("reloading live profile '{name}'");
                }
            }
            Err(_) => {
                eprintln!("d2: profile '{name}' is not live");
                any_err = true;
            }
        }
    }
    Ok(if any_err { 1 } else { 0 })
}

async fn terminate_and_drain(
    child: &ChildPty,
    pty_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    tap: &Arc<Mutex<PassiveTap>>,
    grace: Duration,
) {
    if child.try_wait().is_none() {
        child.signal_terminate();
        let deadline = tokio::time::Instant::now() + grace;
        while child.try_wait().is_none() {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                child.signal_kill();
                break;
            }
            let wait = (deadline - now).min(Duration::from_millis(25));
            match tokio::time::timeout(wait, pty_rx.recv()).await {
                Ok(Some(bytes)) => {
                    let mut stdout = std::io::stdout().lock();
                    let _ = stdout.write_all(&bytes);
                    let _ = stdout.flush();
                    drop(stdout);
                    let mut t = tap.lock().unwrap();
                    let _ = t.feed(&bytes);
                }
                Ok(None) => break,
                Err(_) => {}
            }
        }
        let _ = child.terminate_and_wait(Duration::from_millis(200));
    }
    while let Ok(bytes) = pty_rx.try_recv() {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(&bytes);
        let _ = stdout.flush();
        drop(stdout);
        let mut t = tap.lock().unwrap();
        let _ = t.feed(&bytes);
    }
}

async fn drain_stale_stdin(stdin_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>, dur: Duration) {
    tokio::time::sleep(dur).await;
    while stdin_rx.try_recv().is_ok() {}
}

fn close_open_surface(tap: &Arc<Mutex<PassiveTap>>, mode: Mode) {
    let open_sf = tap.lock().unwrap().open_surface().map(str::to_owned);
    let mut seq = Vec::new();
    if mode == Mode::Tern {
        // Terminate any partial APC/OSC if the child was killed mid-escape,
        // then close any still-open TSP surface with the real `x` verb and
        // reset bracketed paste / kitty keyboard / alternate screen so the
        // next harness always starts on a clean main screen.
        seq.extend_from_slice(b"\x1b\\");
        if let Some(sf) = open_sf {
            let close = format!(
                "\x1b_tsp;x;{{\"id\":{},\"keep\":false}}\x1b\\",
                serde_json::json!(sf)
            );
            seq.extend_from_slice(close.as_bytes());
        }
        seq.extend_from_slice(b"\x1b[?2004l\x1b[<u\x1b[?1049l");
    } else if let Some(sf) = open_sf {
        let close = format!(
            "\x1b_tsp;x;{{\"id\":{},\"keep\":false}}\x1b\\",
            serde_json::json!(sf)
        );
        seq.extend_from_slice(close.as_bytes());
    }
    if !seq.is_empty() {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(&seq);
        let _ = stdout.flush();
    }
}

fn handle_slash_commands(
    commands: Vec<SlashCmd>,
    sess: &Session,
    mode: Mode,
) -> Option<Transition> {
    for cmd in commands {
        match cmd {
            SlashCmd::SwitchHarness(h) => return Some(Transition::SwitchHarness(h)),
            SlashCmd::SwitchSession(name) => {
                if let Err(e) = session::validate_name(&name) {
                    emit_feedback(mode, &e);
                    continue;
                }
                if name == sess.name {
                    emit_feedback(mode, &format!("already in profile '{name}'"));
                    continue;
                }
                if !Session::exists(&name) {
                    emit_feedback(mode, &format_missing_profile(&name));
                    continue;
                }
                if session::is_live(&name) {
                    emit_feedback(
                        mode,
                        &format!("profile '{name}' is already open in another tab"),
                    );
                    continue;
                }
                return Some(Transition::SwitchSession(name));
            }
            SlashCmd::NewSession {
                name,
                harness,
                memory,
            } => {
                if let Err(e) = session::validate_name(&name) {
                    emit_feedback(mode, &e);
                    continue;
                }
                if let Some(m) = &memory
                    && let Err(e) = session::validate_name(m)
                {
                    emit_feedback(mode, &e);
                    continue;
                }
                if Session::exists(&name) {
                    emit_feedback(
                        mode,
                        &format!("profile '{name}' already exists (switch with /d2 {name})"),
                    );
                    continue;
                }
                return Some(Transition::CreateAndSwitch {
                    name,
                    harness,
                    memory,
                });
            }
            SlashCmd::SaveSession(name) => {
                if let Err(e) = session::validate_name(&name) {
                    emit_feedback(mode, &e);
                    continue;
                }
                if name == sess.name {
                    let _ = session::save(sess);
                    emit_feedback(mode, &format!("saved profile '{name}'"));
                    continue;
                }
                if session::is_live(&name) {
                    emit_feedback(
                        mode,
                        &format!("cannot overwrite live profile '{name}' open in another tab"),
                    );
                    continue;
                }
                return Some(Transition::SaveAndAdopt(name));
            }
            SlashCmd::SetMemory(mem) => {
                if let Err(e) = session::validate_name(&mem) {
                    emit_feedback(mode, &e);
                    continue;
                }
                if mem == sess.memory {
                    emit_feedback(mode, &format!("already using memory '{mem}'"));
                    continue;
                }
                return Some(Transition::SetMemory(mem));
            }
            SlashCmd::Reload => return Some(Transition::ReloadSelf),
            SlashCmd::Roll => return Some(Transition::Rollover),
            SlashCmd::Fresh => return Some(Transition::RestartFresh),
            SlashCmd::List => {
                let text = format_sessions_table().unwrap_or_else(|e| e);
                emit_feedback(mode, &text);
            }
            SlashCmd::Status => {
                let resumes: Vec<&str> = sess.resume_ids.keys().map(String::as_str).collect();
                let mode_str = match mode {
                    Mode::Tern => "tern",
                    Mode::Cli => "cli",
                };
                emit_feedback(
                    mode,
                    &format!(
                        "profile={} harness={} memory={} mode={} resumes=[{}] cwd={}",
                        sess.name,
                        sess.harness,
                        sess.memory,
                        mode_str,
                        resumes.join(","),
                        sess.cwd
                    ),
                );
            }
            SlashCmd::Help => {
                emit_feedback(
                    mode,
                    "/d2 <harness> | /d2 <profile> | /d2 new <profile> | /d2 save <profile> | /d2 mem <memory> | /d2 reload | /d2 roll | /d2 ls | /d2 status | /d2 fresh",
                );
            }
            SlashCmd::Error(msg) => emit_feedback(mode, &msg),
        }
    }
    None
}

fn emit_feedback(mode: Mode, message: &str) {
    let mut stdout = std::io::stdout().lock();
    match mode {
        Mode::Cli => {
            let formatted = message.replace('\n', "\r\n");
            let _ = write!(stdout, "\r\n[d2] {formatted}\r\n");
        }
        Mode::Tern => {
            let single_line = message.replace(['\r', '\n'], " | ");
            let _ = write!(stdout, "\x1b]9;d2: {single_line}\x07");
        }
    }
    let _ = stdout.flush();
}

async fn cmd_send(args: &[String]) -> Result<i32, String> {
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        eprintln!(
            "\
USAGE:
  d2 send <PROFILE> [--file <PATH> | --stdin] [--headless] [<PROMPT...>]

Sends a prompt to a d2 profile:
  - If the profile is live, injects the prompt directly into the active session.
  - If detached, runs a headless resumed turn against the profile's active harness,
    cwd, and acta memory, saving any updated resume ID back to the profile."
        );
        return Ok(0);
    }

    let mut profile: Option<String> = None;
    let mut file_path: Option<String> = None;
    let mut read_stdin = false;
    let mut force_headless = false;
    let mut prompt_parts: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-f" | "--file" => {
                i += 1;
                file_path = Some(args.get(i).ok_or("missing value after --file")?.clone());
            }
            "--stdin" => read_stdin = true,
            "--headless" => force_headless = true,
            "--" => {
                prompt_parts.extend(args[i + 1..].iter().cloned());
                break;
            }
            other if profile.is_none() && !other.starts_with('-') => {
                profile = Some(other.to_owned());
            }
            other if profile.is_none() => {
                return Err(format!("unknown option '{other}' for `d2 send`"));
            }
            other => prompt_parts.push(other.to_owned()),
        }
        i += 1;
    }

    let profile = profile.ok_or("usage: d2 send <profile> <prompt...>")?;
    let prompt = if let Some(path) = file_path {
        std::fs::read_to_string(&path)
            .map_err(|e| format!("failed reading prompt file '{path}': {e}"))?
    } else if read_stdin {
        let mut s = String::new();
        std::io::stdin()
            .read_to_string(&mut s)
            .map_err(|e| format!("failed reading prompt from stdin: {e}"))?;
        s
    } else if !prompt_parts.is_empty() {
        prompt_parts.join(" ")
    } else {
        return Err("missing prompt (pass text, --file <path>, or --stdin)".to_owned());
    };

    let outcome = send::send_to_profile(&profile, &prompt, force_headless).await?;
    if !outcome.output.trim().is_empty() {
        println!("{}", outcome.output.trim());
    }
    Ok(outcome.exit_code)
}

fn build_tsp_send_frame(sf: &str, id: &str, text: &str) -> Vec<u8> {
    let payload = serde_json::json!({
        "ev": "send",
        "sf": sf,
        "id": id,
        "text": text,
    })
    .to_string();
    let mut frame = Vec::with_capacity(payload.len() + 16);
    frame.extend_from_slice(b"\x1b_tsp;e;");
    frame.extend_from_slice(payload.as_bytes());
    frame.extend_from_slice(b"\x1b\\");
    frame
}

fn build_cli_send_bytes(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 16);
    if text.contains('\n') {
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(text.as_bytes());
        out.extend_from_slice(b"\x1b[201~\r");
    } else {
        out.extend_from_slice(text.as_bytes());
        out.push(b'\r');
    }
    out
}

async fn handle_ctl(
    stream: UnixStream,
    sess: &Session,
    mode: Mode,
    tap: &Arc<Mutex<PassiveTap>>,
    write_tx: &mpsc::UnboundedSender<Vec<u8>>,
    pending_sends: &mut VecDeque<String>,
) -> Option<Transition> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).await.ok()? == 0 {
        return None;
    }
    let mut stream = reader.into_inner();
    let req: CtlReq = match serde_json::from_str(&line) {
        Ok(r) => r,
        Err(e) => {
            let resp = CtlResp {
                ok: false,
                message: format!("invalid request: {e}"),
                session: None,
                harness: None,
                memory: None,
                pid: None,
            };
            let _ = write_ctl_resp(&mut stream, &resp).await;
            return None;
        }
    };

    match req {
        CtlReq::Status => {
            let resp = CtlResp {
                ok: true,
                message: format!(
                    "profile '{}' running {} (memory={})",
                    sess.name, sess.harness, sess.memory
                ),
                session: Some(sess.name.clone()),
                harness: Some(sess.harness.clone()),
                memory: Some(sess.memory.clone()),
                pid: Some(std::process::id()),
            };
            let _ = write_ctl_resp(&mut stream, &resp).await;
            None
        }
        CtlReq::SendPrompt { text } => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                let resp = CtlResp {
                    ok: false,
                    message: "prompt cannot be empty".to_owned(),
                    session: Some(sess.name.clone()),
                    harness: Some(sess.harness.clone()),
                    memory: Some(sess.memory.clone()),
                    pid: Some(std::process::id()),
                };
                let _ = write_ctl_resp(&mut stream, &resp).await;
                return None;
            }
            let message = match mode {
                Mode::Tern => {
                    let editor = {
                        let t = tap.lock().unwrap();
                        t.sendable_editor()
                            .map(|(sf, id)| (sf.to_owned(), id.to_owned()))
                    };
                    if let Some((sf, id)) = editor {
                        let _ = write_tx.send(build_tsp_send_frame(&sf, &id, trimmed));
                        format!("sent prompt to live profile '{}' ({})", sess.name, sess.harness)
                    } else {
                        if pending_sends.len() >= 64 {
                            pending_sends.pop_front();
                        }
                        pending_sends.push_back(trimmed.to_owned());
                        format!(
                            "queued prompt for live profile '{}' (waiting for composer ready)",
                            sess.name
                        )
                    }
                }
                Mode::Cli => {
                    let _ = write_tx.send(build_cli_send_bytes(trimmed));
                    format!("sent prompt to live profile '{}' ({})", sess.name, sess.harness)
                }
            };
            let resp = CtlResp {
                ok: true,
                message,
                session: Some(sess.name.clone()),
                harness: Some(sess.harness.clone()),
                memory: Some(sess.memory.clone()),
                pid: Some(std::process::id()),
            };
            let _ = write_ctl_resp(&mut stream, &resp).await;
            None
        }
        CtlReq::Reload => {
            let resp = CtlResp {
                ok: true,
                message: format!("reloading live profile '{}' in place", sess.name),
                session: Some(sess.name.clone()),
                harness: Some(sess.harness.clone()),
                memory: Some(sess.memory.clone()),
                pid: Some(std::process::id()),
            };
            let _ = write_ctl_resp(&mut stream, &resp).await;
            Some(Transition::ReloadSelf)
        }
        CtlReq::Switch { harness: target } => {
            let resp = CtlResp {
                ok: true,
                message: format!("switched live profile '{}' -> {target}", sess.name),
                session: Some(sess.name.clone()),
                harness: Some(target.clone()),
                memory: Some(sess.memory.clone()),
                pid: Some(std::process::id()),
            };
            let _ = write_ctl_resp(&mut stream, &resp).await;
            Some(Transition::SwitchHarness(target))
        }
        CtlReq::SwitchSession { session: target } => {
            let valid = session::validate_name(&target).and_then(|_| {
                if !Session::exists(&target) {
                    Err(format_missing_profile(&target))
                } else if target != sess.name && session::is_live(&target) {
                    Err(format!("profile '{target}' is already open in another tab"))
                } else {
                    Ok(())
                }
            });
            match valid {
                Ok(()) => {
                    let resp = CtlResp {
                        ok: true,
                        message: format!("switched live pane '{}' -> '{target}'", sess.name),
                        session: Some(target.clone()),
                        harness: None,
                        memory: None,
                        pid: Some(std::process::id()),
                    };
                    let _ = write_ctl_resp(&mut stream, &resp).await;
                    Some(Transition::SwitchSession(target))
                }
                Err(msg) => {
                    let resp = CtlResp {
                        ok: false,
                        message: msg,
                        session: Some(sess.name.clone()),
                        harness: Some(sess.harness.clone()),
                        memory: Some(sess.memory.clone()),
                        pid: Some(std::process::id()),
                    };
                    let _ = write_ctl_resp(&mut stream, &resp).await;
                    None
                }
            }
        }
    }
}

async fn write_ctl_resp(stream: &mut UnixStream, resp: &CtlResp) -> std::io::Result<()> {
    let line = serde_json::to_string(resp).unwrap_or_default() + "\n";
    stream.write_all(line.as_bytes()).await
}
