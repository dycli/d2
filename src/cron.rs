use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::send;
use crate::session;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Schedule {
    Cron {
        expr: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tz: Option<String>,
    },
    Every {
        spec: String,
    },
    At {
        datetime: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tz: Option<String>,
    },
}

impl Schedule {
    pub fn display(&self) -> String {
        match self {
            Schedule::Cron { expr, tz } => match tz {
                Some(z) => format!("cron:{expr} ({z})"),
                None => format!("cron:{expr}"),
            },
            Schedule::Every { spec } => format!("every:{spec}"),
            Schedule::At { datetime, tz } => match tz {
                Some(z) => format!("at:{datetime} ({z})"),
                None => format!("at:{datetime}"),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronJob {
    pub id: String,
    pub profile: String,
    pub schedule: Schedule,
    pub prompt: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runs: Option<u64>,
    #[serde(default)]
    pub run_count: u64,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_delivery: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CronStore {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub jobs: Vec<CronJob>,
}

fn default_version() -> u32 {
    1
}

impl Default for CronStore {
    fn default() -> Self {
        Self {
            version: 1,
            jobs: Vec::new(),
        }
    }
}

pub fn crons_path() -> PathBuf {
    session::state_dir().join("crons.json")
}

pub fn load_store() -> Result<CronStore, String> {
    let path = crons_path();
    let data = match fs::read_to_string(&path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(CronStore::default()),
        Err(e) => return Err(format!("failed reading {}: {e}", path.display())),
    };
    serde_json::from_str(&data).map_err(|e| format!("failed parsing {}: {e}", path.display()))
}

pub fn save_store(store: &CronStore) -> Result<(), String> {
    let dir = session::state_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("failed creating {}: {e}", dir.display()))?;
    let path = crons_path();
    let tmp = dir.join(format!(".crons.json.tmp.{}", std::process::id()));
    let json =
        serde_json::to_string_pretty(store).map_err(|e| format!("serialize crons failed: {e}"))?;
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("failed writing {}: {e}", tmp.display()))?;
        f.write_all(json.as_bytes())
            .and_then(|_| f.write_all(b"\n"))
            .map_err(|e| format!("failed writing {}: {e}", tmp.display()))?;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, &path).map_err(|e| format!("failed saving {}: {e}", path.display()))
}

pub fn systemd_user_dir() -> Result<PathBuf, String> {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Ok(PathBuf::from(xdg).join("systemd/user"));
    }
    let home = env::var("HOME").map_err(|_| "HOME is not set".to_owned())?;
    Ok(PathBuf::from(home).join(".config/systemd/user"))
}

pub fn unit_stem(id: &str) -> String {
    format!("d2-cron-{id}")
}

fn resolve_d2_binary() -> String {
    if let Ok(home) = env::var("HOME") {
        let stable = PathBuf::from(home).join(".local/state/tern/remote-bin/d2");
        if stable.exists() {
            return stable.to_string_lossy().into_owned();
        }
    }
    env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "d2".to_owned())
}

fn resolve_service_path_env() -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Ok(p) = env::var("PATH") {
        for seg in p.split(':').filter(|s| !s.is_empty()) {
            if !parts.iter().any(|x| x == seg) {
                parts.push(seg.to_owned());
            }
        }
    }
    if let Ok(home) = env::var("HOME") {
        let remote_bin = format!("{home}/.local/state/tern/remote-bin");
        if !parts.iter().any(|x| x == &remote_bin) {
            parts.push(remote_bin);
        }
    }
    for fallback in ["/run/current-system/sw/bin", "/usr/bin", "/bin"] {
        if !parts.iter().any(|x| x == fallback) {
            parts.push(fallback.to_owned());
        }
    }
    parts.join(":")
}

pub fn local_iana_timezone() -> Option<String> {
    if let Ok(tz) = env::var("TZ")
        && !tz.trim().is_empty()
        && !tz.starts_with(':')
    {
        return Some(tz.trim().to_owned());
    }
    let target = fs::read_link("/etc/localtime").ok()?;
    let s = target.to_string_lossy();
    let idx = s.find("zoneinfo/")?;
    let name = &s[idx + "zoneinfo/".len()..];
    (!name.is_empty()).then(|| name.to_owned())
}

fn format_tz_suffix(tz: Option<&str>) -> String {
    let Some(raw) = tz.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    if raw.eq_ignore_ascii_case("local") {
        return String::new();
    }
    if raw.eq_ignore_ascii_case("utc") || raw.eq_ignore_ascii_case("gmt") {
        return " UTC".to_owned();
    }
    if let Some(local) = local_iana_timezone()
        && raw.eq_ignore_ascii_case(&local)
    {
        // Omit suffix when matching /etc/localtime so systemd uses local TZ
        // cleanly (avoids NixOS systemd IANA lookup falling back to UTC).
        return String::new();
    }
    format!(" {raw}")
}

fn translate_numeric_field(
    field: &str,
    lo: u32,
    hi: u32,
    pad2: bool,
    step_base: u32,
) -> Result<String, String> {
    let f = field.trim();
    if f == "*" {
        return Ok("*".to_owned());
    }
    let mut out_parts = Vec::new();
    for raw_part in f.split(',') {
        let part = raw_part.trim();
        if part.is_empty() {
            return Err(format!("empty list item in cron field '{field}'"));
        }
        let (base, step_opt) = match part.split_once('/') {
            Some((b, s)) => {
                let step: u32 = s
                    .parse()
                    .map_err(|_| format!("invalid step '{s}' in cron field '{field}'"))?;
                if step == 0 {
                    return Err(format!("step cannot be 0 in cron field '{field}'"));
                }
                (b.trim(), Some(step))
            }
            None => (part, None),
        };
        let fmt_num = |n: u32| -> String {
            if pad2 {
                format!("{n:02}")
            } else {
                n.to_string()
            }
        };
        let base_str = if base == "*" {
            if step_opt.is_some() {
                fmt_num(step_base)
            } else {
                "*".to_owned()
            }
        } else if let Some((a_s, b_s)) = base.split_once('-') {
            let a: u32 = a_s
                .trim()
                .parse()
                .map_err(|_| format!("invalid range start '{a_s}' in '{field}'"))?;
            let b: u32 = b_s
                .trim()
                .parse()
                .map_err(|_| format!("invalid range end '{b_s}' in '{field}'"))?;
            if a < lo || a > hi || b < lo || b > hi || a > b {
                return Err(format!(
                    "range '{a}-{b}' out of bounds ({lo}..={hi}) in '{field}'"
                ));
            }
            format!("{}..{}", fmt_num(a), fmt_num(b))
        } else {
            let n: u32 = base
                .parse()
                .map_err(|_| format!("invalid value '{base}' in cron field '{field}'"))?;
            if n < lo || n > hi {
                return Err(format!(
                    "value '{n}' out of bounds ({lo}..={hi}) in '{field}'"
                ));
            }
            fmt_num(n)
        };
        match step_opt {
            Some(step) => out_parts.push(format!("{base_str}/{step}")),
            None => out_parts.push(base_str),
        }
    }
    Ok(out_parts.join(","))
}

fn dow_token_to_name(tok: &str) -> Result<&'static str, String> {
    match tok.trim().to_ascii_lowercase().as_str() {
        "0" | "7" | "sun" | "sunday" => Ok("Sun"),
        "1" | "mon" | "monday" => Ok("Mon"),
        "2" | "tue" | "tues" | "tuesday" => Ok("Tue"),
        "3" | "wed" | "wednesday" => Ok("Wed"),
        "4" | "thu" | "thur" | "thurs" | "thursday" => Ok("Thu"),
        "5" | "fri" | "friday" => Ok("Fri"),
        "6" | "sat" | "saturday" => Ok("Sat"),
        other => Err(format!("invalid day-of-week '{other}'")),
    }
}

fn translate_dow_field(field: &str) -> Result<Option<String>, String> {
    let f = field.trim();
    if f == "*" || f == "?" {
        return Ok(None);
    }
    let mut parts = Vec::new();
    for raw_part in f.split(',') {
        let part = raw_part.trim();
        if part.is_empty() {
            return Err(format!("empty day-of-week item in '{field}'"));
        }
        if let Some((a, b)) = part.split_once('-') {
            parts.push(format!(
                "{}..{}",
                dow_token_to_name(a)?,
                dow_token_to_name(b)?
            ));
        } else {
            parts.push(dow_token_to_name(part)?.to_owned());
        }
    }
    Ok(Some(parts.join(",")))
}

/// Converts a 5-field cron expression (`min hour dom month dow`) into a systemd
/// `OnCalendar=` expression.
pub fn cron_to_on_calendar(expr: &str, tz: Option<&str>) -> Result<String, String> {
    let tokens: Vec<&str> = expr.split_whitespace().collect();
    if tokens.len() < 5 || tokens.len() > 6 {
        return Err(format!(
            "cron expression must have 5 fields (min hour dom month dow [tz]), got '{}'",
            expr
        ));
    }
    let effective_tz = tz.or_else(|| tokens.get(5).copied());
    let min = translate_numeric_field(tokens[0], 0, 59, true, 0)?;
    let hour = translate_numeric_field(tokens[1], 0, 23, true, 0)?;
    let dom = translate_numeric_field(tokens[2], 1, 31, true, 1)?;
    let month = translate_numeric_field(tokens[3], 1, 12, true, 1)?;
    let dow = translate_dow_field(tokens[4])?;

    let tz_suffix = format_tz_suffix(effective_tz);
    let core = format!("*-{month}-{dom} {hour}:{min}:00{tz_suffix}");
    match dow {
        Some(d) => Ok(format!("{d} {core}")),
        None => Ok(core),
    }
}

/// Converts `--at` datetime (`YYYY-MM-DD HH:MM[:SS]` or ISO `YYYY-MM-DDTHH:MM[:SS][Z]`)
/// into a systemd `OnCalendar=` expression.
pub fn at_to_on_calendar(datetime: &str, tz: Option<&str>) -> Result<String, String> {
    let raw = datetime.trim();
    let (body, forced_utc) = if let Some(s) = raw.strip_suffix('Z').or_else(|| raw.strip_suffix('z'))
    {
        (s.trim(), true)
    } else {
        (raw, false)
    };
    let normalized = body.replace('T', " ");
    let mut parts = normalized.split_whitespace();
    let Some(date_s) = parts.next() else {
        return Err(format!("invalid --at datetime '{datetime}'"));
    };
    let Some(time_s) = parts.next() else {
        return Err(format!(
            "invalid --at datetime '{datetime}' (expected 'YYYY-MM-DD HH:MM[:SS]')"
        ));
    };
    let inline_tz = parts.next();

    let d_parts: Vec<&str> = date_s.split('-').collect();
    if d_parts.len() != 3 {
        return Err(format!("invalid date '{date_s}' in --at '{datetime}'"));
    }
    let y: u32 = d_parts[0]
        .parse()
        .map_err(|_| format!("invalid year in '{datetime}'"))?;
    let m: u32 = d_parts[1]
        .parse()
        .map_err(|_| format!("invalid month in '{datetime}'"))?;
    let d: u32 = d_parts[2]
        .parse()
        .map_err(|_| format!("invalid day in '{datetime}'"))?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return Err(format!("date out of range in '{datetime}'"));
    }

    let t_parts: Vec<&str> = time_s.split(':').collect();
    if t_parts.len() < 2 || t_parts.len() > 3 {
        return Err(format!("invalid time '{time_s}' in --at '{datetime}'"));
    }
    let hh: u32 = t_parts[0]
        .parse()
        .map_err(|_| format!("invalid hour in '{datetime}'"))?;
    let mm: u32 = t_parts[1]
        .parse()
        .map_err(|_| format!("invalid minute in '{datetime}'"))?;
    let ss: u32 = match t_parts.get(2) {
        Some(s) => s
            .parse()
            .map_err(|_| format!("invalid second in '{datetime}'"))?,
        None => 0,
    };
    if hh > 23 || mm > 59 || ss > 59 {
        return Err(format!("time out of range in '{datetime}'"));
    }

    let effective_tz = if forced_utc {
        Some("UTC")
    } else {
        tz.or(inline_tz)
    };
    let tz_suffix = format_tz_suffix(effective_tz);
    Ok(format!(
        "{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}{tz_suffix}"
    ))
}

/// Converts an interval (`30m`, `2h`, `45s`, `1d`) into a systemd TimeSpan string.
pub fn every_to_systemd_span(spec: &str) -> Result<String, String> {
    let s = spec.trim();
    if s.len() < 2 {
        return Err(format!("invalid interval '{spec}' (use e.g. 30m, 2h, 1d)"));
    }
    let (num_s, unit_s) = s.split_at(s.len() - 1);
    let n: u64 = num_s
        .trim()
        .parse()
        .map_err(|_| format!("invalid interval '{spec}' (use e.g. 30m, 2h, 1d)"))?;
    if n == 0 {
        return Err(format!("interval must be > 0: '{spec}'"));
    }
    let unit = match unit_s.to_ascii_lowercase().as_str() {
        "s" => "s",
        "m" => "min",
        "h" => "h",
        "d" => "d",
        _ => {
            return Err(format!(
                "invalid interval unit in '{spec}' (supported: s, m, h, d)"
            ));
        }
    };
    Ok(format!("{n}{unit}"))
}

fn validate_on_calendar(expr: &str) -> Result<(), String> {
    let out = match Command::new("systemd-analyze")
        .args(["calendar", expr])
        .output()
    {
        Ok(o) => o,
        Err(_) => return Ok(()), // systemd-analyze absent in minimal envs
    };
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("systemd rejected OnCalendar '{expr}': {}", err.trim()));
    }
    Ok(())
}

pub fn render_service_unit(job: &CronJob, d2_bin: &str, path_env: &str) -> String {
    format!(
        "[Unit]\n\
         Description=d2 cron job {id} (profile: {profile})\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         Environment=\"PATH={path_env}\"\n\
         ExecStart={d2_bin} cron _run {id}\n",
        id = job.id,
        profile = job.profile,
    )
}

pub fn render_timer_unit(job: &CronJob) -> Result<String, String> {
    let trigger_lines = match &job.schedule {
        Schedule::Cron { expr, tz } => {
            let cal = cron_to_on_calendar(expr, tz.as_deref())?;
            validate_on_calendar(&cal)?;
            format!("OnCalendar={cal}\n")
        }
        Schedule::At { datetime, tz } => {
            let cal = at_to_on_calendar(datetime, tz.as_deref())?;
            validate_on_calendar(&cal)?;
            format!("OnCalendar={cal}\n")
        }
        Schedule::Every { spec } => {
            let span = every_to_systemd_span(spec)?;
            format!("OnActiveSec={span}\nOnUnitActiveSec={span}\n")
        }
    };
    let stem = unit_stem(&job.id);
    Ok(format!(
        "[Unit]\n\
         Description=Timer for d2 cron job {id} (profile: {profile})\n\
         \n\
         [Timer]\n\
         {trigger_lines}\
         AccuracySec=1s\n\
         Unit={stem}.service\n\
         \n\
         [Install]\n\
         WantedBy=timers.target\n",
        id = job.id,
        profile = job.profile,
    ))
}

fn apply_user_bus_env(cmd: &mut Command) {
    let uid = unsafe { libc::getuid() };
    let runtime_dir = env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("/run/user/{uid}"));
    if Path::new(&runtime_dir).is_dir() {
        cmd.env("XDG_RUNTIME_DIR", &runtime_dir);
        let has_bus = env::var("DBUS_SESSION_BUS_ADDRESS")
            .ok()
            .is_some_and(|s| !s.trim().is_empty());
        if !has_bus {
            let bus = format!("{runtime_dir}/bus");
            if Path::new(&bus).exists() {
                cmd.env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={bus}"));
            }
        }
    }
}

fn systemctl_user(args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("systemctl");
    cmd.arg("--user").args(args);
    apply_user_bus_env(&mut cmd);
    let out = cmd
        .output()
        .map_err(|e| format!("failed running `systemctl --user`: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let std_o = String::from_utf8_lossy(&out.stdout);
        let detail = if !err.trim().is_empty() {
            err.trim()
        } else {
            std_o.trim()
        };
        return Err(format!("systemctl --user {} failed: {detail}", args.join(" ")));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn install_units_for_job(job: &CronJob) -> Result<(), String> {
    let dir = systemd_user_dir()?;
    fs::create_dir_all(&dir).map_err(|e| format!("failed creating {}: {e}", dir.display()))?;
    let stem = unit_stem(&job.id);
    let d2_bin = resolve_d2_binary();
    let path_env = resolve_service_path_env();

    let svc = render_service_unit(job, &d2_bin, &path_env);
    let timer = render_timer_unit(job)?;

    fs::write(dir.join(format!("{stem}.service")), svc)
        .map_err(|e| format!("failed writing {stem}.service: {e}"))?;
    fs::write(dir.join(format!("{stem}.timer")), timer)
        .map_err(|e| format!("failed writing {stem}.timer: {e}"))?;

    systemctl_user(&["daemon-reload"])?;
    let timer_unit = format!("{stem}.timer");
    if job.enabled {
        systemctl_user(&["enable", "--now", &timer_unit])?;
    } else {
        let _ = systemctl_user(&["disable", "--now", &timer_unit]);
    }
    Ok(())
}

fn remove_units_for_job(id: &str) -> Result<(), String> {
    let dir = systemd_user_dir()?;
    let stem = unit_stem(id);
    let timer_unit = format!("{stem}.timer");
    let _ = systemctl_user(&["disable", "--now", &timer_unit]);
    let _ = fs::remove_file(dir.join(format!("{stem}.timer")));
    let _ = fs::remove_file(dir.join(format!("{stem}.service")));
    let _ = systemctl_user(&["daemon-reload"]);
    Ok(())
}

fn timer_next_trigger(id: &str) -> String {
    let unit = format!("{}.timer", unit_stem(id));
    let mut cmd = Command::new("systemctl");
    cmd.args(["--user", "show", "-p", "NextElapseUSecRealtime", "--value", &unit]);
    apply_user_bus_env(&mut cmd);
    let Ok(out) = cmd.output() else {
        return "-".to_owned();
    };
    if !out.status.success() {
        return "-".to_owned();
    }
    let val = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if val.is_empty() || val == "n/a" {
        "-".to_owned()
    } else {
        val
    }
}

pub fn print_cron_usage() {
    eprintln!(
        "\
d2 cron — harness-agnostic persistent events bound to d2 profiles (systemd --user timers)

USAGE:
  d2 cron ls
  d2 cron add <ID> --profile <NAME> (--cron <EXPR> | --every <DUR> | --at <DATETIME>)
              [--tz <TZ>] [--max-runs <N>] (--prompt <TEXT> | --prompt-file <PATH> | --stdin)
  d2 cron show <ID>
  d2 cron fire <ID> [--headless]
  d2 cron pause <ID>
  d2 cron resume <ID>
  d2 cron rm <ID>
  d2 cron logs <ID> [-n <LINES>]
  d2 cron sync"
    );
}

pub async fn cmd_cron(args: &[String]) -> Result<i32, String> {
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print_cron_usage();
        return Ok(0);
    }
    match args[0].as_str() {
        "ls" | "list" => cmd_cron_ls(),
        "add" | "set" => cmd_cron_add(&args[1..]),
        "show" => cmd_cron_show(&args[1..]),
        "fire" | "run" => cmd_cron_run(&args[1..], false).await,
        "_run" => cmd_cron_run(&args[1..], true).await,
        "pause" | "disable" => cmd_cron_toggle(&args[1..], false),
        "resume" | "enable" => cmd_cron_toggle(&args[1..], true),
        "rm" | "remove" | "delete" => cmd_cron_rm(&args[1..]),
        "logs" | "log" => cmd_cron_logs(&args[1..]),
        "sync" => cmd_cron_sync(),
        other => Err(format!(
            "unknown `d2 cron` subcommand '{other}' (run `d2 cron --help`)"
        )),
    }
}

fn cmd_cron_ls() -> Result<i32, String> {
    let store = load_store()?;
    if store.jobs.is_empty() {
        println!("no d2 cron jobs (create one with `d2 cron add <id> --profile bob ...`)");
        return Ok(0);
    }
    println!(
        "{:<24} {:<8} {:<12} {:<24} {:<10} {}",
        "ID", "STATE", "PROFILE", "SCHEDULE", "LAST", "NEXT"
    );
    for j in &store.jobs {
        let state = if j.enabled { "active" } else { "paused" };
        let last = match (&j.last_delivery, &j.last_status) {
            (Some(d), Some(s)) if s == "ok" => d.clone(),
            (_, Some(s)) => s.chars().take(10).collect(),
            _ => "-".to_owned(),
        };
        let next = if j.enabled {
            timer_next_trigger(&j.id)
        } else {
            "-".to_owned()
        };
        println!(
            "{:<24} {:<8} {:<12} {:<24} {:<10} {}",
            j.id,
            state,
            j.profile,
            j.schedule.display(),
            last,
            next
        );
    }
    Ok(0)
}

fn cmd_cron_show(args: &[String]) -> Result<i32, String> {
    let Some(id) = args.first() else {
        return Err("usage: d2 cron show <id>".to_owned());
    };
    let store = load_store()?;
    let Some(job) = store.jobs.iter().find(|j| &j.id == id) else {
        return Err(format!("cron job '{id}' not found"));
    };
    println!(
        "{}",
        serde_json::to_string_pretty(job).unwrap_or_default()
    );
    Ok(0)
}

fn cmd_cron_add(args: &[String]) -> Result<i32, String> {
    let mut id: Option<String> = None;
    let mut profile: Option<String> = None;
    let mut cron_expr: Option<String> = None;
    let mut every_spec: Option<String> = None;
    let mut at_dt: Option<String> = None;
    let mut tz: Option<String> = None;
    let mut max_runs: Option<u64> = None;
    let mut prompt: Option<String> = None;
    let mut prompt_file: Option<String> = None;
    let mut read_stdin = false;
    let mut enabled = true;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-p" | "--profile" => {
                i += 1;
                profile = Some(
                    args.get(i)
                        .ok_or("missing value after --profile")?
                        .clone(),
                );
            }
            "--cron" => {
                i += 1;
                cron_expr = Some(args.get(i).ok_or("missing value after --cron")?.clone());
            }
            "--every" => {
                i += 1;
                every_spec = Some(args.get(i).ok_or("missing value after --every")?.clone());
            }
            "--at" => {
                i += 1;
                at_dt = Some(args.get(i).ok_or("missing value after --at")?.clone());
            }
            "--tz" => {
                i += 1;
                tz = Some(args.get(i).ok_or("missing value after --tz")?.clone());
            }
            "--max-runs" => {
                i += 1;
                let v = args.get(i).ok_or("missing value after --max-runs")?;
                max_runs = Some(v.parse().map_err(|_| format!("invalid --max-runs '{v}'"))?);
            }
            "--prompt" => {
                i += 1;
                prompt = Some(args.get(i).ok_or("missing value after --prompt")?.clone());
            }
            "--prompt-file" | "--file" => {
                i += 1;
                prompt_file = Some(
                    args.get(i)
                        .ok_or("missing value after --prompt-file")?
                        .clone(),
                );
            }
            "--stdin" => read_stdin = true,
            "--paused" | "--disabled" => enabled = false,
            other if !other.starts_with('-') && id.is_none() => {
                id = Some(other.to_owned());
            }
            other => return Err(format!("unknown argument '{other}' for `d2 cron add`")),
        }
        i += 1;
    }

    let id = session::validate_name(
        id.as_deref()
            .ok_or("usage: d2 cron add <id> --profile <name> (--cron|--every|--at) --prompt <text>")?,
    )?;
    let profile = session::validate_name(
        profile
            .as_deref()
            .ok_or("missing required --profile <name>")?,
    )?;
    if !session::Session::exists(&profile) {
        return Err(format!(
            "profile '{profile}' does not exist (create it with `d2 new {profile}`)"
        ));
    }

    let sched_count = [cron_expr.is_some(), every_spec.is_some(), at_dt.is_some()]
        .into_iter()
        .filter(|b| *b)
        .count();
    if sched_count != 1 {
        return Err("specify exactly one of --cron, --every, or --at".to_owned());
    }

    let schedule = if let Some(expr) = cron_expr {
        Schedule::Cron { expr, tz }
    } else if let Some(spec) = every_spec {
        Schedule::Every { spec }
    } else {
        if max_runs.is_none() {
            max_runs = Some(1);
        }
        Schedule::At {
            datetime: at_dt.unwrap(),
            tz,
        }
    };

    let prompt_text = if let Some(p) = prompt {
        p
    } else if let Some(path) = prompt_file {
        fs::read_to_string(Path::new(&path))
            .map_err(|e| format!("failed reading prompt file '{path}': {e}"))?
    } else if read_stdin {
        let mut s = String::new();
        std::io::stdin()
            .read_to_string(&mut s)
            .map_err(|e| format!("failed reading prompt from stdin: {e}"))?;
        s
    } else {
        return Err("missing prompt (pass --prompt, --prompt-file, or --stdin)".to_owned());
    };
    if prompt_text.trim().is_empty() {
        return Err("prompt cannot be empty".to_owned());
    }

    let mut store = load_store()?;
    let now = session::now_unix();
    let job = CronJob {
        id: id.clone(),
        profile: profile.clone(),
        schedule,
        prompt: prompt_text,
        enabled,
        max_runs,
        run_count: 0,
        created_at: now,
        last_run: None,
        last_status: None,
        last_delivery: None,
    };

    // Validate & install systemd timer/service before persisting.
    install_units_for_job(&job)?;

    if let Some(slot) = store.jobs.iter_mut().find(|j| j.id == id) {
        *slot = job.clone();
    } else {
        store.jobs.push(job.clone());
    }
    save_store(&store)?;

    println!(
        "d2 cron: saved '{}' -> profile '{}' ({}) [next: {}]",
        job.id,
        job.profile,
        job.schedule.display(),
        if job.enabled {
            timer_next_trigger(&job.id)
        } else {
            "paused".to_owned()
        }
    );
    Ok(0)
}

async fn cmd_cron_run(args: &[String], internal_timer_run: bool) -> Result<i32, String> {
    let mut id: Option<String> = None;
    let mut force_headless = false;
    for a in args {
        match a.as_str() {
            "--headless" => force_headless = true,
            other if !other.starts_with('-') && id.is_none() => id = Some(other.to_owned()),
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    let id = id.ok_or("usage: d2 cron fire <id> [--headless]")?;

    let store = load_store()?;
    let Some(job) = store.jobs.iter().find(|j| j.id == id).cloned() else {
        return Err(format!("cron job '{id}' not found"));
    };
    if internal_timer_run && !job.enabled {
        return Ok(0);
    }

    let result = send::send_to_profile(&job.profile, &job.prompt, force_headless).await;
    let now = session::now_unix();

    let mut store = load_store()?;
    let mut auto_disable = false;
    if let Some(slot) = store.jobs.iter_mut().find(|j| j.id == id) {
        slot.last_run = Some(now);
        match &result {
            Ok(outcome) => {
                slot.run_count += 1;
                slot.last_status = Some("ok".to_owned());
                slot.last_delivery = Some(outcome.delivery.clone());
                if let Some(limit) = slot.max_runs
                    && slot.run_count >= limit
                {
                    slot.enabled = false;
                    auto_disable = true;
                }
            }
            Err(err) => {
                slot.last_status = Some(format!("error: {err}"));
            }
        }
    }
    let _ = save_store(&store);

    if auto_disable {
        let timer_unit = format!("{}.timer", unit_stem(&id));
        let _ = systemctl_user(&["disable", "--now", &timer_unit]);
    }

    match result {
        Ok(outcome) => {
            if !outcome.output.trim().is_empty() {
                println!("{}", outcome.output.trim());
            }
            Ok(outcome.exit_code)
        }
        Err(err) => Err(err),
    }
}

fn cmd_cron_toggle(args: &[String], enable: bool) -> Result<i32, String> {
    let Some(id) = args.first() else {
        return Err(format!(
            "usage: d2 cron {} <id>",
            if enable { "resume" } else { "pause" }
        ));
    };
    let mut store = load_store()?;
    let Some(job) = store.jobs.iter_mut().find(|j| &j.id == id) else {
        return Err(format!("cron job '{id}' not found"));
    };
    job.enabled = enable;
    let snapshot = job.clone();
    install_units_for_job(&snapshot)?;
    save_store(&store)?;
    println!(
        "d2 cron: {} '{}'",
        if enable { "resumed" } else { "paused" },
        id
    );
    Ok(0)
}

fn cmd_cron_rm(args: &[String]) -> Result<i32, String> {
    let Some(id) = args.first() else {
        return Err("usage: d2 cron rm <id>".to_owned());
    };
    let mut store = load_store()?;
    let before = store.jobs.len();
    store.jobs.retain(|j| &j.id != id);
    if store.jobs.len() == before {
        return Err(format!("cron job '{id}' not found"));
    }
    remove_units_for_job(id)?;
    save_store(&store)?;
    println!("d2 cron: removed '{id}'");
    Ok(0)
}

fn cmd_cron_logs(args: &[String]) -> Result<i32, String> {
    let mut id: Option<String> = None;
    let mut lines: String = "40".to_owned();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-n" | "--lines" => {
                i += 1;
                lines = args.get(i).ok_or("missing value after -n")?.clone();
            }
            other if !other.starts_with('-') && id.is_none() => id = Some(other.to_owned()),
            other => return Err(format!("unknown argument '{other}'")),
        }
        i += 1;
    }
    let id = id.ok_or("usage: d2 cron logs <id> [-n <lines>]")?;
    let unit = format!("{}.service", unit_stem(&id));
    let mut cmd = Command::new("journalctl");
    cmd.args(["--user", "-u", &unit, "-n", &lines, "--no-pager"]);
    apply_user_bus_env(&mut cmd);
    let status = cmd
        .status()
        .map_err(|e| format!("failed running journalctl: {e}"))?;
    Ok(status.code().unwrap_or(0))
}

fn cmd_cron_sync() -> Result<i32, String> {
    let store = load_store()?;
    for job in &store.jobs {
        install_units_for_job(job)?;
    }
    println!("d2 cron: synced {} job(s)", store.jobs.len());
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_cron_expressions_to_on_calendar() {
        assert_eq!(
            cron_to_on_calendar("0 3 * * *", None).unwrap(),
            "*-*-* 03:00:00"
        );
        assert_eq!(
            cron_to_on_calendar("30 3 * * *", Some("UTC")).unwrap(),
            "*-*-* 03:30:00 UTC"
        );
        assert_eq!(
            cron_to_on_calendar("15 8,14 * * *", None).unwrap(),
            "*-*-* 08,14:15:00"
        );
        assert_eq!(
            cron_to_on_calendar("0 8 27 12 *", None).unwrap(),
            "*-12-27 08:00:00"
        );
        assert_eq!(
            cron_to_on_calendar("*/15 * * * *", None).unwrap(),
            "*-*-* *:00/15:00"
        );
        assert_eq!(
            cron_to_on_calendar("0 9 * * 1-5", None).unwrap(),
            "Mon..Fri *-*-* 09:00:00"
        );
        // Inline local TZ matches /etc/localtime -> omits suffix so systemd stays in local TZ.
        if let Some(local) = local_iana_timezone() {
            assert_eq!(
                cron_to_on_calendar("0 3 * * *", Some(&local)).unwrap(),
                "*-*-* 03:00:00"
            );
        }
        // Validate every translated expression with systemd-analyze when present.
        for expr in [
            "*-*-* 03:00:00",
            "*-*-* 03:30:00 UTC",
            "*-*-* 08,14:15:00",
            "*-12-27 08:00:00",
            "*-*-* *:00/15:00",
            "Mon..Fri *-*-* 09:00:00",
        ] {
            validate_on_calendar(expr).unwrap();
        }
    }

    #[test]
    fn translates_at_and_every_schedules() {
        assert_eq!(
            at_to_on_calendar("2026-12-27 08:00", None).unwrap(),
            "2026-12-27 08:00:00"
        );
        assert_eq!(
            at_to_on_calendar("2026-12-27T13:00:00Z", None).unwrap(),
            "2026-12-27 13:00:00 UTC"
        );
        assert_eq!(every_to_systemd_span("30m").unwrap(), "30min");
        assert_eq!(every_to_systemd_span("2h").unwrap(), "2h");
        assert!(every_to_systemd_span("0m").is_err());
    }
}
