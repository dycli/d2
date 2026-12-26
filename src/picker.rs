use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::harness::Mode;
use crate::session::{self, Session};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdhocSpec {
    pub harness: String,
    pub memory: String,
    pub model: Option<String>,
    pub cwd: String,
    pub prompt: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickChoice {
    Profile {
        name: String,
        prompt: Option<String>,
    },
    FocusPane {
        name: String,
        pane_id: String,
    },
    Adhoc(AdhocSpec),
    Cancel,
}

#[derive(Clone, Debug)]
struct ProfileEntry {
    name: String,
    harness: String,
    memory: String,
    cwd: String,
    live: bool,
    tern_pane: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActivePicker {
    None,
    Config, // native k:"picker" with tabs: Harness | Model | Memory
    Folder, // native k:"picker" for choosing launch directory
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigTab {
    Harness,
    Model,
    Memory,
}

impl ConfigTab {
    fn id(self) -> &'static str {
        match self {
            Self::Harness => "harness",
            Self::Model => "model",
            Self::Memory => "memory",
        }
    }

    fn from_id(s: &str) -> Option<Self> {
        match s {
            "harness" => Some(Self::Harness),
            "model" => Some(Self::Model),
            "memory" => Some(Self::Memory),
            _ => None,
        }
    }
}

const HARNESSES: &[(&str, &str)] = &[
    ("omp", "Oh My Pi coding agent (native Tern UI)"),
    ("claude", "Claude Code via Tern ACP"),
    ("agy", "Antigravity via Tern ACP"),
    ("codex", "OpenAI Codex via Tern ACP"),
    ("vibe", "Mistral Vibe via Tern ACP"),
];

fn short_model_name(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches(|c| c == '"' || c == '\'');
    trimmed
        .rsplit('/')
        .next()
        .unwrap_or(trimmed)
        .to_owned()
}

fn read_omp_default_model() -> Option<String> {
    let home = env::var("HOME").ok()?;
    let text = fs::read_to_string(format!("{home}/.omp/agent/config.yml")).ok()?;
    let mut in_roles = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("modelRoles:") {
            in_roles = true;
            continue;
        }
        if in_roles {
            if !line.starts_with(' ') && !line.starts_with('\t') && !trimmed.is_empty() {
                break;
            }
            if let Some(rest) = trimmed.strip_prefix("default:") {
                let name = short_model_name(rest);
                if !name.is_empty() {
                    return Some(name);
                }
            }
        }
    }
    None
}

fn read_claude_default_model() -> Option<String> {
    let home = env::var("HOME").ok()?;
    let text = fs::read_to_string(format!("{home}/.claude/settings.json")).ok()?;
    let val: Value = serde_json::from_str(&text).ok()?;
    let raw = val.get("model").and_then(Value::as_str)?;
    let name = short_model_name(raw);
    (!name.is_empty()).then_some(name)
}

fn read_codex_default_model() -> Option<String> {
    let home = env::var("HOME").ok()?;
    let text = fs::read_to_string(format!("{home}/.codex/config.toml")).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("model") {
            let rest = rest.trim_start();
            if let Some(rhs) = rest.strip_prefix('=') {
                let name = short_model_name(rhs);
                if !name.is_empty() {
                    return Some(name);
                }
            }
        }
    }
    None
}

fn resolve_default_model(harness: &str) -> String {
    match harness {
        "omp" => read_omp_default_model().unwrap_or_else(|| "gemini-4-neon".to_owned()),
        "claude" => read_claude_default_model().unwrap_or_else(|| "opus".to_owned()),
        "codex" => read_codex_default_model().unwrap_or_else(|| "gpt-5.4".to_owned()),
        "agy" => "gemini-4-neon".to_owned(),
        "vibe" => "devstral".to_owned(),
        _ => "gemini-4-neon".to_owned(),
    }
}

fn base_model_presets_for(harness: &str) -> &'static [(&'static str, &'static str)] {
    match harness {
        "omp" => &[
            ("gemini-4-neon", "Google Gemini 4 Neon"),
            ("opus", "Anthropic Claude Opus"),
            ("sonnet", "Anthropic Claude Sonnet"),
            ("gpt-5.4", "OpenAI GPT-5.4"),
            ("deepseek-v4.1-flash", "DeepSeek v4.1 Flash"),
        ],
        "claude" => &[
            ("claude-opus-5-6", "Claude Opus 5.6"),
            ("opus", "Claude Opus"),
            ("sonnet", "Claude Sonnet"),
            ("haiku", "Claude Haiku"),
        ],
        "agy" => &[
            ("gemini-4-neon", "Google Gemini 4 Neon"),
            ("opus", "Claude Opus"),
            ("sonnet", "Claude Sonnet"),
        ],
        "codex" => &[
            ("gpt-5.4", "OpenAI GPT-5.4"),
            ("o3", "OpenAI o3"),
        ],
        "vibe" => &[("devstral", "Mistral Devstral")],
        _ => &[],
    }
}

/// Returns `(model_id, description, is_harness_default)` with the harness's resolved
/// default model listed first (never the literal string `"default"`).
fn resolved_models_for(harness: &str) -> Vec<(String, String, bool)> {
    let def = resolve_default_model(harness);
    let base = base_model_presets_for(harness);
    let mut out: Vec<(String, String, bool)> = Vec::new();

    if let Some((_, desc)) = base.iter().find(|(id, _)| *id == def) {
        out.push((def.clone(), (*desc).to_owned(), true));
    } else {
        out.push((def.clone(), format!("Configured {harness} default"), true));
    }
    for (id, desc) in base {
        if *id != def {
            out.push(((*id).to_owned(), (*desc).to_owned(), false));
        }
    }
    out
}

fn discover_memories() -> Vec<String> {
    let mut mems = Vec::new();
    let dir = env::var("ACTA_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|h| format!("{h}/memories"))
        .unwrap_or_else(|| "/srv/storage/acta/memories".to_owned());

    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|s| s.to_str()) == Some("db")
                && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                && !stem.is_empty()
            {
                mems.push(stem.to_owned());
            }
        }
    }
    if !mems.iter().any(|m| m == "main") {
        mems.push("main".to_owned());
    }
    mems.sort();
    mems.dedup();
    if let Some(pos) = mems.iter().position(|m| m == "main") {
        let m = mems.remove(pos);
        mems.insert(0, m);
    }
    mems
}

fn discover_folders(current_cwd: &str, sessions: &[Session]) -> Vec<String> {
    let mut dirs: Vec<String> = Vec::new();
    let mut push_dir = |p: String| {
        if Path::new(&p).is_dir() && !dirs.iter().any(|d| d == &p) {
            dirs.push(p);
        }
    };

    push_dir(current_cwd.to_owned());
    for s in sessions {
        push_dir(s.cwd.clone());
    }
    if let Ok(home) = env::var("HOME")
        && !home.is_empty()
    {
        let ark = format!("{home}/ark");
        if Path::new(&ark).is_dir() {
            push_dir(ark.clone());
            if let Ok(entries) = fs::read_dir(&ark) {
                let mut subs: Vec<String> = entries
                    .flatten()
                    .filter_map(|e| {
                        let p = e.path();
                        let name = e.file_name();
                        let name_s = name.to_string_lossy();
                        if p.is_dir() && !name_s.starts_with('.') {
                            Some(p.to_string_lossy().into_owned())
                        } else {
                            None
                        }
                    })
                    .collect();
                subs.sort();
                for sub in subs {
                    push_dir(sub);
                }
            }
        }
        push_dir(home);
    }
    dirs
}

/// Queries a live profile's control socket for its PID and inspects `/proc/<pid>/environ`
/// to discover its `TERN_PANE` block ID so clicking a live profile can jump right to its tab.
fn query_live_tern_pane(profile: &str) -> Option<String> {
    let sock = session::socket_path(profile);
    let mut stream = StdUnixStream::connect(&sock).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(120)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(120)));
    stream.write_all(b"{\"cmd\":\"status\"}\n").ok()?;
    stream.flush().ok()?;
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut line).ok()?;
    let val: Value = serde_json::from_str(line.trim()).ok()?;
    let pid = val.get("pid").and_then(Value::as_u64)?;
    let raw = fs::read(format!("/proc/{pid}/environ")).ok()?;
    for entry in raw.split(|b| *b == 0) {
        if let Some(rest) = entry.strip_prefix(b"TERN_PANE=") {
            let s = String::from_utf8_lossy(rest).trim().to_owned();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

struct PickerState {
    reason: String,
    cwd: String,
    folders: Vec<String>,
    profiles: Vec<ProfileEntry>,
    memories: Vec<String>,
    harness: String,
    model_override: Option<String>,
    memory: String,
    draft_units: Vec<u16>,
    draft_cursor: usize,
    active_picker: ActivePicker,
    config_tab: ConfigTab,
    picker_query: String,
    picker_selected: Option<String>,
    cli_selected: usize,
}

impl PickerState {
    fn from_sessions(
        sessions: Vec<Session>,
        reason: &str,
        default_harness: &str,
        default_memory: &str,
        cwd: &str,
    ) -> Self {
        let folders = discover_folders(cwd, &sessions);
        let mut profiles: Vec<ProfileEntry> = sessions
            .into_iter()
            .map(|s| {
                let live = session::is_live(&s.name);
                let tern_pane = if live {
                    query_live_tern_pane(&s.name)
                } else {
                    None
                };
                ProfileEntry {
                    name: s.name,
                    harness: s.harness,
                    memory: s.memory,
                    cwd: s.cwd,
                    live,
                    tern_pane,
                }
            })
            .collect();
        // Detached profiles first (alphabetical), then live profiles (alphabetical).
        profiles.sort_by(|a, b| a.live.cmp(&b.live).then_with(|| a.name.cmp(&b.name)));

        let mut memories = discover_memories();
        if !memories.iter().any(|m| m == default_memory) {
            memories.push(default_memory.to_owned());
        }

        Self {
            reason: reason.to_owned(),
            cwd: cwd.to_owned(),
            folders,
            profiles,
            memories,
            harness: default_harness.to_owned(),
            model_override: None,
            memory: default_memory.to_owned(),
            draft_units: Vec::new(),
            draft_cursor: 0,
            active_picker: ActivePicker::None,
            config_tab: ConfigTab::Harness,
            picker_query: String::new(),
            picker_selected: None,
            cli_selected: 0,
        }
    }

    fn active_model(&self) -> String {
        self.model_override
            .clone()
            .unwrap_or_else(|| resolve_default_model(&self.harness))
    }

    fn selector_label(&self) -> String {
        let model = self.active_model();
        if self.memory != "main" {
            format!("{} · {} · {}", self.harness, model, self.memory)
        } else {
            format!("{} · {}", self.harness, model)
        }
    }

    fn set_model(&mut self, model_id: &str) {
        if model_id == resolve_default_model(&self.harness) {
            self.model_override = None;
        } else {
            self.model_override = Some(model_id.to_owned());
        }
    }

    fn draft_text(&self) -> String {
        String::from_utf16_lossy(&self.draft_units)
    }

    fn trimmed_prompt(&self) -> Option<String> {
        let s = self.draft_text();
        let t = s.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_owned())
        }
    }

    fn apply_edit(&mut self, from: usize, to: usize, text: &str, cursor: Option<usize>) {
        let len = self.draft_units.len();
        let f = from.min(len);
        let t = to.min(len).max(f);
        let ins: Vec<u16> = text.encode_utf16().collect();
        let ins_len = ins.len();
        self.draft_units.splice(f..t, ins);
        self.draft_cursor = cursor
            .unwrap_or(f + ins_len)
            .min(self.draft_units.len());
    }

    fn insert_char(&mut self, ch: char) {
        let mut buf = [0u16; 2];
        let units = ch.encode_utf16(&mut buf);
        let pos = self.draft_cursor.min(self.draft_units.len());
        self.draft_units.splice(pos..pos, units.iter().copied());
        self.draft_cursor = pos + units.len();
    }

    fn backspace(&mut self) -> bool {
        let pos = self.draft_cursor.min(self.draft_units.len());
        if pos == 0 {
            return false;
        }
        self.draft_units.remove(pos - 1);
        self.draft_cursor = pos - 1;
        true
    }

    fn clear_draft(&mut self) {
        self.draft_units.clear();
        self.draft_cursor = 0;
    }

    fn set_harness(&mut self, h: &str) {
        if self.harness != h {
            self.harness = h.to_owned();
            self.model_override = None;
        }
    }

    fn cycle_harness(&mut self) {
        let idx = HARNESSES
            .iter()
            .position(|(h, _)| *h == self.harness)
            .unwrap_or(0);
        let (next, _) = HARNESSES[(idx + 1) % HARNESSES.len()];
        self.set_harness(next);
    }

    fn cycle_model(&mut self) {
        let models = resolved_models_for(&self.harness);
        if models.is_empty() {
            return;
        }
        let cur = self.active_model();
        let idx = models.iter().position(|(m, _, _)| m == &cur).unwrap_or(0);
        let (next, _, _) = &models[(idx + 1) % models.len()];
        self.set_model(next);
    }

    fn cycle_memory(&mut self) {
        if self.memories.is_empty() {
            return;
        }
        let idx = self
            .memories
            .iter()
            .position(|m| m == &self.memory)
            .unwrap_or(0);
        self.memory = self.memories[(idx + 1) % self.memories.len()].clone();
    }

    fn open_picker(&mut self, kind: ActivePicker) {
        if self.active_picker == kind {
            self.close_picker();
            return;
        }
        self.active_picker = kind;
        self.picker_query.clear();
        self.picker_selected = self.default_picker_selection();
    }

    fn close_picker(&mut self) {
        self.active_picker = ActivePicker::None;
        self.picker_query.clear();
        self.picker_selected = None;
    }

    fn set_config_tab(&mut self, tab: ConfigTab) {
        self.config_tab = tab;
        self.picker_query.clear();
        self.picker_selected = self.default_picker_selection();
    }

    fn default_picker_selection(&self) -> Option<String> {
        let visible = self.visible_picker_ids();
        let preferred: Option<String> = match self.active_picker {
            ActivePicker::Config => match self.config_tab {
                ConfigTab::Harness => Some(self.harness.clone()),
                ConfigTab::Model => Some(self.active_model()),
                ConfigTab::Memory => Some(self.memory.clone()),
            },
            ActivePicker::Folder => Some(self.cwd.clone()),
            ActivePicker::None => None,
        };
        if let Some(p) = preferred
            && visible.iter().any(|id| id == &p)
        {
            return Some(p);
        }
        visible.into_iter().next()
    }

    fn visible_picker_ids(&self) -> Vec<String> {
        let q = self.picker_query.trim().to_ascii_lowercase();
        let matches = |label: &str, detail: &str| -> bool {
            q.is_empty()
                || label.to_ascii_lowercase().contains(&q)
                || detail.to_ascii_lowercase().contains(&q)
        };
        match self.active_picker {
            ActivePicker::Config => match self.config_tab {
                ConfigTab::Harness => HARNESSES
                    .iter()
                    .filter(|(id, desc)| matches(id, desc))
                    .map(|(id, _)| (*id).to_owned())
                    .collect(),
                ConfigTab::Model => resolved_models_for(&self.harness)
                    .into_iter()
                    .filter(|(id, desc, _)| matches(id, desc))
                    .map(|(id, _, _)| id)
                    .collect(),
                ConfigTab::Memory => self
                    .memories
                    .iter()
                    .filter(|m| matches(m, ""))
                    .cloned()
                    .collect(),
            },
            ActivePicker::Folder => self
                .folders
                .iter()
                .filter(|d| matches(d, ""))
                .cloned()
                .collect(),
            ActivePicker::None => Vec::new(),
        }
    }

    fn picker_move(&mut self, delta: isize) -> bool {
        let ids = self.visible_picker_ids();
        if ids.is_empty() {
            self.picker_selected = None;
            return false;
        }
        let cur = self
            .picker_selected
            .as_deref()
            .and_then(|s| ids.iter().position(|id| id == s))
            .unwrap_or(0);
        let len = ids.len() as isize;
        let next = ((cur as isize + delta).rem_euclid(len)) as usize;
        let next_id = ids[next].clone();
        let changed = self.picker_selected.as_deref() != Some(next_id.as_str());
        self.picker_selected = Some(next_id);
        changed
    }

    fn sync_picker_selection(&mut self) {
        let ids = self.visible_picker_ids();
        if let Some(sel) = &self.picker_selected
            && ids.iter().any(|id| id == sel)
        {
            return;
        }
        self.picker_selected = ids.into_iter().next();
    }

    fn activate_picker_item(&mut self, item_id: &str) {
        match self.active_picker {
            ActivePicker::Config => match self.config_tab {
                ConfigTab::Harness => {
                    self.set_harness(item_id);
                    self.close_picker();
                }
                ConfigTab::Model => {
                    self.set_model(item_id);
                    self.close_picker();
                }
                ConfigTab::Memory => {
                    self.memory = item_id.to_owned();
                    self.close_picker();
                }
            },
            ActivePicker::Folder => {
                self.cwd = item_id.to_owned();
                self.close_picker();
            }
            ActivePicker::None => {}
        }
    }

    fn adhoc_choice(&self) -> PickChoice {
        PickChoice::Adhoc(AdhocSpec {
            harness: self.harness.clone(),
            memory: self.memory.clone(),
            model: self.model_override.clone(),
            cwd: self.cwd.clone(),
            prompt: self.trimmed_prompt(),
        })
    }

    fn profile_choice(&self, name: &str) -> Option<PickChoice> {
        let entry = self.profiles.iter().find(|p| p.name == name)?;
        if entry.live {
            entry.tern_pane.as_ref().map(|pane_id| PickChoice::FocusPane {
                name: entry.name.clone(),
                pane_id: pane_id.clone(),
            })
        } else {
            Some(PickChoice::Profile {
                name: entry.name.clone(),
                prompt: self.trimmed_prompt(),
            })
        }
    }

    fn cli_detached(&self) -> Vec<&ProfileEntry> {
        self.profiles.iter().filter(|p| !p.live).collect()
    }

    fn cli_live(&self) -> Vec<&ProfileEntry> {
        self.profiles.iter().filter(|p| p.live).collect()
    }

    fn cli_selectable_len(&self) -> usize {
        self.cli_detached().len() + 1
    }

    fn cli_move_up(&mut self) -> bool {
        let len = self.cli_selectable_len();
        if len <= 1 {
            return false;
        }
        self.cli_selected = if self.cli_selected == 0 {
            len - 1
        } else {
            self.cli_selected - 1
        };
        true
    }

    fn cli_move_down(&mut self) -> bool {
        let len = self.cli_selectable_len();
        if len <= 1 {
            return false;
        }
        self.cli_selected = (self.cli_selected + 1) % len;
        true
    }

    fn cli_confirm(&self) -> PickChoice {
        let det = self.cli_detached();
        if self.cli_selected < det.len() {
            PickChoice::Profile {
                name: det[self.cli_selected].name.clone(),
                prompt: self.trimmed_prompt(),
            }
        } else {
            self.adhoc_choice()
        }
    }

    fn pick_digit(&self, digit: u8) -> Option<PickChoice> {
        if !(b'1'..=b'9').contains(&digit) {
            return None;
        }
        let idx = (digit - b'1') as usize;
        let det = self.cli_detached();
        det.get(idx).map(|e| PickChoice::Profile {
            name: e.name.clone(),
            prompt: self.trimmed_prompt(),
        })
    }
}

fn shorten_home(path: &str) -> String {
    if let Ok(home) = env::var("HOME")
        && !home.is_empty()
    {
        if path == home {
            return "~".to_owned();
        }
        if let Some(rest) = path.strip_prefix(&format!("{home}/")) {
            return format!("~/{rest}");
        }
    }
    path.to_owned()
}

pub fn run_picker(
    mode: Mode,
    reason: &str,
    default_harness: &str,
    default_memory: &str,
    cwd: &str,
) -> Result<PickChoice, String> {
    let sessions = session::list().map_err(|e| format!("failed listing profiles: {e}"))?;
    let mut state = PickerState::from_sessions(sessions, reason, default_harness, default_memory, cwd);

    match mode {
        Mode::Tern => run_tern_picker(&mut state),
        Mode::Cli => run_cli_picker(&mut state),
    }
}

const PICK_SF: &str = "d2-pick";

// Mirrors omp's exact Tern welcome stage & floating composer box:
// centered wordmark + animated omp-intro() pixel ridge + rounded composer with
// ONE picker pill, folder button, round send button, and quick profile buttons underneath.
const PICKER_CSS: &str = "\
@keyframes d2-rise {\
  from { opacity: 0; transform: translateY(10px); }\
  to { opacity: 1; transform: translateY(0); }\
}\
@keyframes d2-clock {\
  from { -stencil-time: 0; }\
  to { -stencil-time: 3600; }\
}\
[data-role='d2.stage'] {\
  position: relative;\
  flex: 1 0 auto;\
  width: 100%;\
  overflow: hidden;\
  display: flex;\
  flex-direction: column;\
  align-items: center;\
  justify-content: center;\
  padding: 24px 16px 8vh;\
  box-sizing: border-box;\
  font-family: var(--sans);\
  user-select: none;\
}\
[data-role='d2.sky'] {\
  position: absolute;\
  left: 0;\
  right: 0;\
  top: 50%;\
  transform: translateY(-78%);\
  height: 300px;\
  pointer-events: none;\
  z-index: 0;\
  background-image: omp-intro(var(--rd-intro, glyphs) band, var(--t1), var(--data-3, var(--accent)), var(--data-7, var(--t2)), var(--data-4, var(--ok)), var(--a2, var(--accent)));\
  background-size: 100% 100%;\
  background-repeat: no-repeat;\
  opacity: 0.94;\
  animation: d2-clock 3600s steps(36000) infinite;\
}\
[data-role='d2.shell'] {\
  position: relative;\
  z-index: 1;\
  width: 100%;\
  max-width: 680px;\
  display: flex;\
  flex-direction: column;\
  align-items: center;\
  gap: 20px;\
  animation: d2-rise 220ms var(--out, ease-out) both;\
}\
[data-role='d2.hero'] {\
  display: flex;\
  flex-direction: column;\
  align-items: center;\
  gap: 3px;\
  text-align: center;\
  margin-bottom: 6px;\
}\
[data-role='d2.wordmark'] {\
  font-family: var(--sans);\
  font-size: 34px;\
  font-weight: 700;\
  letter-spacing: -0.04em;\
  line-height: 1;\
  color: var(--t1);\
}\
[data-role='d2.ver'] {\
  font-family: var(--mono);\
  font-size: 11px;\
  color: var(--t3);\
}\
[data-role='d2.composer.wrap'] {\
  width: 100%;\
}\
[data-role='d2.composer.wrap'] [data-role='omp.editor'] {\
  margin: 0;\
  padding: 18px 20px 14px;\
  gap: 32px;\
  min-height: 124px;\
  border-radius: 22px;\
  box-sizing: border-box;\
}\
[data-role='d2.composer.wrap'] [data-role='omp.composer.bar'] {\
  margin: 0;\
  gap: 10px;\
  min-height: 34px;\
}\
[data-role='d2.composer.wrap'] [data-role='omp.composer.model'] {\
  height: 30px;\
  padding: 0 12px;\
  gap: 7px;\
  border-radius: 999px;\
  background: var(--fill-1, rgba(255, 255, 255, 0.03));\
  border: 1px solid var(--l2);\
  color: var(--t1);\
  font-size: 12.5px;\
}\
[data-role='d2.composer.wrap'] [data-role='omp.composer.model']:hover {\
  background: var(--fill-2);\
  border-color: var(--l3);\
}\
[data-role='d2.composer.wrap'] [data-role='omp.composer.send'] .kbd {\
  width: 34px;\
  height: 34px;\
  min-width: 34px;\
  border-radius: 999px;\
  font-size: 13px;\
}\
[data-role='d2.folder'] {\
  display: inline-flex;\
  flex-direction: row;\
  align-items: center;\
  gap: 6px;\
  height: 30px;\
  padding: 0 8px;\
  border-radius: 8px;\
  color: var(--t3);\
  font-family: var(--mono);\
  font-size: 12.5px;\
  cursor: pointer;\
  transition: background-color 110ms var(--ease, ease), color 110ms var(--ease, ease);\
}\
[data-role='d2.folder']:hover,\
[data-role='d2.folder']:active {\
  background: var(--fill-2);\
  color: var(--t1);\
}\
[data-role='d2.profiles'] {\
  width: 100%;\
  display: flex;\
  flex-direction: row;\
  align-items: center;\
  justify-content: center;\
  flex-wrap: wrap;\
  gap: 8px;\
}\
[data-role='d2.pbtn'] {\
  display: inline-flex;\
  flex-direction: row;\
  align-items: center;\
  gap: 7px;\
  min-height: 36px;\
  padding: 0 13px;\
  margin: 2px;\
  box-sizing: border-box;\
  border-radius: 999px;\
  background: var(--bg-4);\
  border: 1px solid var(--l2);\
  color: var(--t1);\
  font-size: 12.5px;\
  cursor: pointer;\
  transition: background-color 110ms var(--ease, ease), border-color 110ms var(--ease, ease);\
}\
[data-role='d2.pbtn']:hover,\
[data-role='d2.pbtn']:active {\
  background: var(--fill-2);\
  border-color: var(--l3);\
}\
[data-role='d2.pbtn'][data-mark='disabled'] {\
  opacity: 0.45;\
  cursor: default;\
}\
[data-role='d2.pdot.live'] {\
  color: var(--ok, #4ade80);\
  font-size: 9px;\
  margin-right: 4px;\
}\
[data-role='d2.pdot.idle'] {\
  color: var(--t4);\
  font-size: 9px;\
  margin-right: 4px;\
}\
[data-role='d2.pname'] {\
  color: var(--t1);\
  font-weight: 500;\
  margin-right: 5px;\
}\
[data-role='d2.phar'] {\
  color: var(--t3);\
  font-family: var(--mono);\
  font-size: 11px;\
}\
";

fn substring_hits(label: &str, query: &str) -> Vec<Value> {
    let q = query.trim();
    if q.is_empty() {
        return Vec::new();
    }
    let lower_l = label.to_ascii_lowercase();
    let lower_q = q.to_ascii_lowercase();
    if let Some(byte_pos) = lower_l.find(&lower_q) {
        let from = label[..byte_pos].encode_utf16().count();
        let to = from + label[byte_pos..byte_pos + lower_q.len()].encode_utf16().count();
        vec![json!([from, to])]
    } else {
        Vec::new()
    }
}

/// Builds Tern's native `k: "picker"` glass sheet (`omp-pickers.css`), anchored to `d2_composer`.
fn build_native_picker_node(state: &PickerState) -> Option<Value> {
    if state.active_picker == ActivePicker::None {
        return None;
    }

    let mut items: Vec<Value> = Vec::new();
    let mut order: Vec<Value> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let q = state.picker_query.trim();
    let matches = |label: &str, detail: &str| -> bool {
        if q.is_empty() {
            return true;
        }
        let ql = q.to_ascii_lowercase();
        label.to_ascii_lowercase().contains(&ql) || detail.to_ascii_lowercase().contains(&ql)
    };

    let mut props = match state.active_picker {
        ActivePicker::Config => {
            let (noun, placeholder) = match state.config_tab {
                ConfigTab::Harness => {
                    for (id, desc) in HARNESSES {
                        if !matches(id, desc) {
                            continue;
                        }
                        let mut item = json!({
                            "id": id,
                            "label": [{ "t": id }],
                            "detail": [{ "t": desc }],
                            "mono": true
                        });
                        let hits = substring_hits(id, q);
                        if !hits.is_empty() {
                            item["hits"] = Value::Array(hits);
                        }
                        items.push(item);
                        order.push(json!(id));
                    }
                    current.push(state.harness.clone());
                    ("harnesses", "Filter harnesses…")
                }
                ConfigTab::Model => {
                    for (id, desc, is_def) in resolved_models_for(&state.harness) {
                        if !matches(&id, &desc) {
                            continue;
                        }
                        let mut item = json!({
                            "id": id,
                            "label": [{ "t": id }],
                            "detail": [{ "t": desc }],
                            "mono": true
                        });
                        if is_def {
                            item["badges"] = json!([{ "text": "default", "tone": "accent" }]);
                        }
                        let hits = substring_hits(&id, q);
                        if !hits.is_empty() {
                            item["hits"] = Value::Array(hits);
                        }
                        items.push(item);
                        order.push(json!(id));
                    }
                    current.push(state.active_model());
                    ("models", "Filter models…")
                }
                ConfigTab::Memory => {
                    for mem in &state.memories {
                        if !matches(mem, "") {
                            continue;
                        }
                        let mut item = json!({
                            "id": mem,
                            "label": [{ "t": mem }],
                            "detail": [{ "t": "acta memory" }],
                            "mono": true
                        });
                        let hits = substring_hits(mem, q);
                        if !hits.is_empty() {
                            item["hits"] = Value::Array(hits);
                        }
                        items.push(item);
                        order.push(json!(mem));
                    }
                    current.push(state.memory.clone());
                    ("memories", "Filter memories…")
                }
            };

            json!({
                "size": "md",
                "anchor": "composer",
                "preview": "none",
                "layout": "rows",
                "title": [{ "t": "Session Settings" }],
                "subtitle": [{ "t": format!("{} · {} · mem {}", state.harness, state.active_model(), state.memory) }],
                "noun": noun,
                "tabs": [
                    { "id": "harness", "label": "Harness", "count": HARNESSES.len() },
                    { "id": "model", "label": "Model", "count": resolved_models_for(&state.harness).len() },
                    { "id": "memory", "label": "Memory", "count": state.memories.len() }
                ],
                "tab": state.config_tab.id(),
                "query": state.picker_query,
                "cursor": state.picker_query.encode_utf16().count(),
                "placeholder": placeholder,
                "items": items,
                "order": order,
                "current": current,
                "tap": "activate",
                "actions": [
                    { "id": "confirm", "label": "Select", "keys": ["enter"], "primary": true },
                    { "id": "close", "label": "Close", "keys": ["esc"] }
                ]
            })
        }
        ActivePicker::Folder => {
            for dir in &state.folders {
                if !matches(dir, "") {
                    continue;
                }
                let mut item = json!({
                    "id": dir,
                    "label": [{ "t": dir }],
                    "mono": true
                });
                let hits = substring_hits(dir, q);
                if !hits.is_empty() {
                    item["hits"] = Value::Array(hits);
                }
                items.push(item);
                order.push(json!(dir));
            }
            current.push(state.cwd.clone());

            json!({
                "size": "md",
                "anchor": "composer",
                "preview": "none",
                "layout": "rows",
                "title": [{ "t": "Working Folder" }],
                "subtitle": [{ "t": "Directory for this ad-hoc session" }],
                "noun": "folders",
                "query": state.picker_query,
                "cursor": state.picker_query.encode_utf16().count(),
                "placeholder": "Filter folders…",
                "items": items,
                "order": order,
                "current": current,
                "tap": "activate",
                "actions": [
                    { "id": "confirm", "label": "Use folder", "keys": ["enter"], "primary": true },
                    { "id": "close", "label": "Close", "keys": ["esc"] }
                ]
            })
        }
        ActivePicker::None => unreachable!(),
    };

    if let Some(sel) = &state.picker_selected {
        props["selected"] = json!(sel);
    }

    Some(json!({
        "id": "d2_picker",
        "k": "picker",
        "p": props
    }))
}

fn selector_spans(state: &PickerState) -> Value {
    json!([
        { "t": format!("{} ", state.selector_label()) },
        { "t": "⌄", "s": "dim" }
    ])
}

fn build_composer_node(state: &PickerState) -> Value {
    // Exact native Tern harness composer structure (`omp.editor` + `omp.composer.line` +
    // `omp.composer.bar` + `omp.composer.model` + `omp.composer.send`) styled by Tern's
    // built-in `omp-composer.css` so there is no default .sf-editor focus box.
    json!({
        "id": "d2_composer_wrap",
        "k": "col",
        "p": { "role": "d2.composer.wrap" },
        "c": [
            {
                "id": "d2_composer",
                "k": "col",
                "p": {
                    "role": "omp.editor",
                    "composerPart": "composer"
                },
                "c": [
                    {
                        "id": "d2_line",
                        "k": "row",
                        "p": {
                            "role": "omp.composer.line",
                            "align": "start",
                            "gap": "sm"
                        },
                        "c": [
                            {
                                "id": "d2_prompt",
                                "k": "editor",
                                "p": {
                                    "text": state.draft_text(),
                                    "cursor": state.draft_cursor,
                                    "maxLines": 5,
                                    "sendable": true,
                                    "placeholder": "What are we cooking?"
                                }
                            }
                        ]
                    },
                    {
                        "id": "d2_bar",
                        "k": "row",
                        "p": {
                            "role": "omp.composer.bar",
                            "align": "center",
                            "gap": "sm"
                        },
                        "c": [
                            {
                                "id": "d2_selector",
                                "k": "row",
                                "p": {
                                    "role": "omp.composer.model",
                                    "align": "center",
                                    "gap": "xs",
                                    "actions": { "click": "open:config" }
                                },
                                "c": [
                                    {
                                        "id": "d2_sel_ico",
                                        "k": "icon",
                                        "p": { "name": "model" }
                                    },
                                    {
                                        "id": "d2_sel_v",
                                        "k": "text",
                                        "p": {
                                            "spans": selector_spans(state)
                                        }
                                    }
                                ]
                            },
                            {
                                "id": "d2_folder",
                                "k": "row",
                                "p": {
                                    "role": "d2.folder",
                                    "align": "center",
                                    "gap": "xs",
                                    "actions": { "click": "open:folder" }
                                },
                                "c": [
                                    {
                                        "id": "d2_fld_ico",
                                        "k": "icon",
                                        "p": { "name": "folder" }
                                    },
                                    {
                                        "id": "d2_fld_v",
                                        "k": "el",
                                        "p": { "tag": "span", "text": state.cwd }
                                    }
                                ]
                            },
                            {
                                "id": "d2_gap",
                                "k": "row",
                                "p": { "grow": 1 }
                            },
                            {
                                "id": "d2_go",
                                "k": "kbd",
                                "p": {
                                    "role": "omp.composer.send",
                                    "keys": ["enter"],
                                    "title": "Send  ⏎",
                                    "actions": { "click": "launch_adhoc" }
                                }
                            }
                        ]
                    }
                ]
            }
        ]
    })
}

fn build_shell_root(state: &PickerState) -> Value {
    let mut shell_children: Vec<Value> = vec![
        json!({
            "id": "d2_hero",
            "k": "col",
            "p": { "role": "d2.hero" },
            "c": [
                { "id": "d2_wordmark", "k": "el", "p": { "tag": "span", "role": "d2.wordmark", "text": "d2" } },
                { "id": "d2_ver", "k": "el", "p": { "tag": "span", "role": "d2.ver", "text": format!("v{}", env!("CARGO_PKG_VERSION")) } }
            ]
        }),
        build_composer_node(state),
    ];

    // Quick-select profile buttons underneath the composer:
    // - Detached profiles open & resume that profile.
    // - Live profiles with a known Tern pane jump straight to that tab and close this one.
    // - Live profiles without a Tern pane are disabled (cannot be picked).
    if !state.profiles.is_empty() {
        let mut buttons = Vec::new();
        for (idx, entry) in state.profiles.iter().enumerate() {
            let clickable = !entry.live || entry.tern_pane.is_some();
            let mut p = json!({ "role": "d2.pbtn" });
            if clickable {
                p["actions"] = json!({ "click": format!("profile:{}", entry.name) });
                if entry.live {
                    p["title"] = json!(format!("Jump to open '{}' tab", entry.name));
                } else {
                    p["title"] = json!(format!("Resume '{}' ({})", entry.name, entry.harness));
                }
            } else {
                p["mark"] = json!("disabled");
                p["title"] = json!(format!("'{}' is already open outside Tern", entry.name));
            }
            let dot_role = if entry.live {
                "d2.pdot.live"
            } else {
                "d2.pdot.idle"
            };
            let dot_text = if entry.live { "●" } else { "○" };

            buttons.push(json!({
                "id": format!("d2_pbtn_{idx}"),
                "k": "row",
                "p": p,
                "c": [
                    { "id": format!("d2_pdot_{idx}"), "k": "el", "p": { "tag": "span", "role": dot_role, "text": dot_text } },
                    { "id": format!("d2_pnm_{idx}"), "k": "el", "p": { "tag": "span", "role": "d2.pname", "text": entry.name } },
                    { "id": format!("d2_phr_{idx}"), "k": "el", "p": { "tag": "span", "role": "d2.phar", "text": entry.harness } }
                ]
            }));
        }
        shell_children.push(json!({
            "id": "d2_profiles",
            "k": "row",
            "p": { "role": "d2.profiles" },
            "c": buttons
        }));
    }

    json!({
        "id": "main",
        "k": "col",
        "c": [
            {
                "id": "d2_stage",
                "k": "col",
                "p": { "role": "d2.stage" },
                "c": [
                    { "id": "d2_sky", "k": "el", "p": { "tag": "div", "role": "d2.sky" } },
                    { "id": "d2_shell", "k": "col", "p": { "role": "d2.shell" }, "c": shell_children }
                ]
            }
        ]
    })
}

fn build_tsp_open_and_initial_frame(state: &PickerState) -> Vec<u8> {
    let sheet = json!({
        "sf": PICK_SF,
        "name": "main",
        "css": PICKER_CSS
    });
    let frame = json!({
        "sf": PICK_SF,
        "s": 1,
        "ops": [
            ["add", "main", PICK_SF, Value::Null, build_shell_root(state)],
            ["add", "layer", PICK_SF, Value::Null, { "id": "layer", "k": "col", "c": [] }],
            ["focus", "d2_prompt"]
        ]
    });

    let mut out = Vec::new();
    out.extend_from_slice(
        b"\x1b_tsp;q;{\"q\":\"hello\",\"v\":[1],\"app\":\"d2\",\"features\":[\"edit\",\"undo\",\"send\",\"picker-tap\"]}\x1b\\",
    );
    out.extend_from_slice(
        format!(
            "\x1b_tsp;o;{{\"id\":\"{PICK_SF}\",\"mode\":\"screen\",\"title\":\"d2\",\"font\":\"sans\"}}\x1b\\"
        )
        .as_bytes(),
    );
    out.extend_from_slice(b"\x1b_tsp;s;");
    out.extend_from_slice(sheet.to_string().as_bytes());
    out.extend_from_slice(b"\x1b\\");
    out.extend_from_slice(b"\x1b_tsp;f;");
    out.extend_from_slice(frame.to_string().as_bytes());
    out.extend_from_slice(b"\x1b\\");
    out
}

fn build_tsp_sync_frame(
    seq: u64,
    state: &PickerState,
    picker_was_mounted: bool,
) -> (Vec<u8>, bool) {
    let mut ops: Vec<Value> = Vec::new();

    if picker_was_mounted {
        ops.push(json!(["del", "d2_picker"]));
    }
    let picker_now_mounted = if let Some(node) = build_native_picker_node(state) {
        ops.push(json!(["add", "d2_picker", "layer", Value::Null, node]));
        true
    } else {
        ops.push(json!(["focus", "d2_prompt"]));
        false
    };

    let mark = |active: bool| if active { json!("open") } else { Value::Null };
    ops.push(json!(["set", "d2_selector", { "mark": mark(state.active_picker == ActivePicker::Config) }]));
    ops.push(json!(["set", "d2_sel_v", { "spans": selector_spans(state) }]));
    ops.push(json!(["set", "d2_folder", { "mark": mark(state.active_picker == ActivePicker::Folder) }]));
    ops.push(json!(["set", "d2_fld_v", { "text": state.cwd }]));

    let frame = json!({
        "sf": PICK_SF,
        "s": seq,
        "ops": ops
    });
    let mut out = Vec::new();
    out.extend_from_slice(b"\x1b_tsp;f;");
    out.extend_from_slice(frame.to_string().as_bytes());
    out.extend_from_slice(b"\x1b\\");
    (out, picker_now_mounted)
}

fn build_tsp_set_picker_selected(seq: u64, selected: &str) -> Vec<u8> {
    let frame = json!({
        "sf": PICK_SF,
        "s": seq,
        "ops": [
            ["set", "d2_picker", { "selected": selected }]
        ]
    });
    let mut out = Vec::new();
    out.extend_from_slice(b"\x1b_tsp;f;");
    out.extend_from_slice(frame.to_string().as_bytes());
    out.extend_from_slice(b"\x1b\\");
    out
}

fn build_tsp_set_editor(seq: u64, state: &PickerState) -> Vec<u8> {
    let frame = json!({
        "sf": PICK_SF,
        "s": seq,
        "ops": [
            ["set", "d2_prompt", { "text": state.draft_text(), "cursor": state.draft_cursor }]
        ]
    });
    let mut out = Vec::new();
    out.extend_from_slice(b"\x1b_tsp;f;");
    out.extend_from_slice(frame.to_string().as_bytes());
    out.extend_from_slice(b"\x1b\\");
    out
}

fn tsp_close_bytes() -> Vec<u8> {
    format!("\x1b_tsp;x;{{\"id\":\"{PICK_SF}\",\"keep\":false}}\x1b\\").into_bytes()
}

struct PickerRawGuard {
    fd: i32,
    saved: Option<libc::termios>,
}

impl PickerRawGuard {
    fn enter(fd: i32) -> Self {
        unsafe {
            let mut orig: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut orig) != 0 {
                return Self { fd, saved: None };
            }
            let mut raw = orig;
            libc::cfmakeraw(&mut raw);
            raw.c_oflag |= libc::OPOST;
            let _ = libc::tcsetattr(fd, libc::TCSANOW, &raw);
            Self {
                fd,
                saved: Some(orig),
            }
        }
    }
}

impl Drop for PickerRawGuard {
    fn drop(&mut self) {
        if let Some(orig) = &self.saved {
            unsafe {
                let _ = libc::tcsetattr(self.fd, libc::TCSANOW, orig);
            }
        }
    }
}

struct TspSurfaceGuard;

impl Drop for TspSurfaceGuard {
    fn drop(&mut self) {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(&tsp_close_bytes());
        let _ = stdout.flush();
    }
}

struct AltScreenGuard;

impl AltScreenGuard {
    fn enter() -> Self {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(b"\x1b[?1049h\x1b[?25l");
        let _ = stdout.flush();
        Self
    }
}

impl Drop for AltScreenGuard {
    fn drop(&mut self) {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(b"\x1b[?25h\x1b[?1049l");
        let _ = stdout.flush();
    }
}

enum PickerInput {
    Action {
        id: Option<String>,
        act: String,
        value: Option<String>,
    },
    SelectItem(String),
    ActivateItem(String),
    Edit {
        from: usize,
        to: usize,
        text: String,
        cursor: Option<usize>,
    },
    Send(String),
    Up,
    Down,
    Enter,
    Tab,
    Backspace,
    ClearLine,
    Char(char),
    Cancel,
}

fn parse_picker_stream(buf: &mut Vec<u8>) -> Vec<PickerInput> {
    let mut events = Vec::new();
    let mut i = 0;

    while i < buf.len() {
        // APC frame: ESC _ ... ESC \
        if buf[i] == 0x1b && i + 1 < buf.len() && buf[i + 1] == b'_' {
            if let Some(rel_end) = find_bytes(&buf[i + 2..], b"\x1b\\") {
                let payload = &buf[i + 2..i + 2 + rel_end];
                if let Some(json_bytes) = payload.strip_prefix(b"tsp;e;")
                    && let Ok(val) = serde_json::from_slice::<Value>(json_bytes)
                {
                    let node_id = val.get("id").and_then(Value::as_str).map(str::to_owned);
                    let value = val.get("value").and_then(Value::as_str).map(str::to_owned);
                    match val.get("ev").and_then(Value::as_str) {
                        Some("action") => {
                            if let Some(act) = val.get("act").and_then(Value::as_str) {
                                events.push(PickerInput::Action {
                                    id: node_id,
                                    act: act.to_owned(),
                                    value,
                                });
                            }
                        }
                        Some("select") => {
                            if let Some(item) = val.get("item").and_then(Value::as_str) {
                                events.push(PickerInput::SelectItem(item.to_owned()));
                            }
                        }
                        Some("activate") => {
                            if let Some(item) = val.get("item").and_then(Value::as_str) {
                                events.push(PickerInput::ActivateItem(item.to_owned()));
                            }
                        }
                        Some("edit") => {
                            let from = val.get("from").and_then(Value::as_u64).unwrap_or(0) as usize;
                            let to = val.get("to").and_then(Value::as_u64).unwrap_or(from as u64) as usize;
                            let text = val.get("text").and_then(Value::as_str).unwrap_or("").to_owned();
                            let cursor = val.get("cursor").and_then(Value::as_u64).map(|v| v as usize);
                            events.push(PickerInput::Edit { from, to, text, cursor });
                        }
                        Some("send") => {
                            let text = val.get("text").and_then(Value::as_str).unwrap_or("").to_owned();
                            events.push(PickerInput::Send(text));
                        }
                        _ => {}
                    }
                }
                i = i + 2 + rel_end + 2;
                continue;
            }
            break;
        }

        // CSI sequence: ESC [ ...
        if buf[i] == 0x1b && i + 1 < buf.len() && buf[i + 1] == b'[' {
            let mut end = i + 2;
            while end < buf.len() && !(0x40..=0x7e).contains(&buf[end]) {
                end += 1;
            }
            if end >= buf.len() {
                break;
            }
            let seq = &buf[i..=end];
            if seq == b"\x1b[A" {
                events.push(PickerInput::Up);
            } else if seq == b"\x1b[B" {
                events.push(PickerInput::Down);
            } else if matches!(
                seq,
                b"\x1b[13u" | b"\x1b[13;1u" | b"\x1b[13;1:1u" | b"\x1b[27;1;13~"
            ) {
                events.push(PickerInput::Enter);
            } else if matches!(seq, b"\x1b[9u" | b"\x1b[9;1u") {
                events.push(PickerInput::Tab);
            } else if matches!(seq, b"\x1b[127u" | b"\x1b[127;1u" | b"\x1b[8u") {
                events.push(PickerInput::Backspace);
            } else if matches!(seq, b"\x1b[27u" | b"\x1b[27;1u" | b"\x1b[27;1:1u") {
                events.push(PickerInput::Cancel);
            }
            i = end + 1;
            continue;
        }

        if buf[i] == 0x1b {
            if i + 1 == buf.len() {
                events.push(PickerInput::Cancel);
                i += 1;
                break;
            }
            if buf[i + 1] == b'O' {
                if i + 2 < buf.len() {
                    match buf[i + 2] {
                        b'A' => events.push(PickerInput::Up),
                        b'B' => events.push(PickerInput::Down),
                        _ => {}
                    }
                    i += 3;
                    continue;
                }
                break;
            }
            i += 1;
            continue;
        }

        match buf[i] {
            b'\r' | b'\n' => {
                events.push(PickerInput::Enter);
                i += 1;
            }
            b'\t' => {
                events.push(PickerInput::Tab);
                i += 1;
            }
            0x7f | 0x08 => {
                events.push(PickerInput::Backspace);
                i += 1;
            }
            0x15 => {
                events.push(PickerInput::ClearLine);
                i += 1;
            }
            0x03 | 0x04 => {
                events.push(PickerInput::Cancel);
                i += 1;
            }
            b if b >= 0x20 && b < 0x7f => {
                events.push(PickerInput::Char(b as char));
                i += 1;
            }
            b if b >= 0x80 => {
                let tail = &buf[i..];
                match std::str::from_utf8(tail) {
                    Ok(s) => {
                        if let Some(ch) = s.chars().next() {
                            events.push(PickerInput::Char(ch));
                            i += ch.len_utf8();
                        } else {
                            i += 1;
                        }
                    }
                    Err(e) => {
                        if e.valid_up_to() > 0 {
                            let valid = &tail[..e.valid_up_to()];
                            for ch in std::str::from_utf8(valid).unwrap().chars() {
                                events.push(PickerInput::Char(ch));
                            }
                            i += e.valid_up_to();
                        } else if e.error_len().is_none() {
                            break;
                        } else {
                            i += e.error_len().unwrap_or(1);
                        }
                    }
                }
            }
            _ => {
                i += 1;
            }
        }
    }

    if i > 0 {
        buf.drain(..i);
    }
    events
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn run_tern_picker(state: &mut PickerState) -> Result<PickChoice, String> {
    let _raw = PickerRawGuard::enter(std::io::stdin().as_raw_fd());
    let _surface = TspSurfaceGuard;

    {
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(&build_tsp_open_and_initial_frame(state))
            .and_then(|_| stdout.flush())
            .map_err(|e| format!("failed rendering Tern launchpad: {e}"))?;
    }

    let mut stdin = std::io::stdin().lock();
    let mut raw_buf = [0u8; 4096];
    let mut stream_buf: Vec<u8> = Vec::new();
    let mut seq: u64 = 2;
    let mut picker_mounted = false;

    let sync = |st: &PickerState, seq: &mut u64, mounted: &mut bool| {
        let (bytes, now_mounted) = build_tsp_sync_frame(*seq, st, *mounted);
        *mounted = now_mounted;
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(&bytes);
        let _ = stdout.flush();
        *seq += 1;
    };

    loop {
        let n = stdin
            .read(&mut raw_buf)
            .map_err(|e| format!("failed reading input: {e}"))?;
        if n == 0 {
            return Ok(PickChoice::Cancel);
        }
        stream_buf.extend_from_slice(&raw_buf[..n]);

        for ev in parse_picker_stream(&mut stream_buf) {
            match ev {
                PickerInput::Action { id, act, value } => {
                    if id.as_deref() == Some("d2_picker") {
                        match act.as_str() {
                            "tab" => {
                                if let Some(tab) = value.as_deref().and_then(ConfigTab::from_id) {
                                    state.set_config_tab(tab);
                                    sync(state, &mut seq, &mut picker_mounted);
                                }
                            }
                            "confirm" => {
                                if let Some(sel) = state.picker_selected.clone() {
                                    state.activate_picker_item(&sel);
                                    sync(state, &mut seq, &mut picker_mounted);
                                }
                            }
                            "close" | "cancel" => {
                                state.close_picker();
                                sync(state, &mut seq, &mut picker_mounted);
                            }
                            "clear" => {
                                state.picker_query.clear();
                                state.sync_picker_selection();
                                sync(state, &mut seq, &mut picker_mounted);
                            }
                            _ => {}
                        }
                        continue;
                    }

                    if let Some(name) = act.strip_prefix("profile:") {
                        if let Some(choice) = state.profile_choice(name) {
                            return Ok(choice);
                        }
                    } else if act == "launch_adhoc" || act == "submit" {
                        return Ok(state.adhoc_choice());
                    } else if act == "open:config" {
                        state.open_picker(ActivePicker::Config);
                        sync(state, &mut seq, &mut picker_mounted);
                    } else if act == "open:folder" {
                        state.open_picker(ActivePicker::Folder);
                        sync(state, &mut seq, &mut picker_mounted);
                    }
                }
                PickerInput::SelectItem(item_id) => {
                    if state.active_picker != ActivePicker::None {
                        state.picker_selected = Some(item_id);
                        if let Some(sel) = &state.picker_selected {
                            let mut stdout = std::io::stdout().lock();
                            let _ = stdout.write_all(&build_tsp_set_picker_selected(seq, sel));
                            let _ = stdout.flush();
                            seq += 1;
                        }
                    }
                }
                PickerInput::ActivateItem(item_id) => {
                    if state.active_picker != ActivePicker::None {
                        state.activate_picker_item(&item_id);
                        sync(state, &mut seq, &mut picker_mounted);
                    }
                }
                PickerInput::Edit { from, to, text, cursor } => {
                    state.apply_edit(from, to, &text, cursor);
                    let mut stdout = std::io::stdout().lock();
                    let _ = stdout.write_all(&build_tsp_set_editor(seq, state));
                    let _ = stdout.flush();
                    seq += 1;
                }
                PickerInput::Send(text) => {
                    state.draft_units = text.encode_utf16().collect();
                    state.draft_cursor = state.draft_units.len();
                    return Ok(state.adhoc_choice());
                }
                PickerInput::Up => {
                    if state.active_picker != ActivePicker::None && state.picker_move(-1) {
                        if let Some(sel) = &state.picker_selected {
                            let mut stdout = std::io::stdout().lock();
                            let _ = stdout.write_all(&build_tsp_set_picker_selected(seq, sel));
                            let _ = stdout.flush();
                            seq += 1;
                        }
                    }
                }
                PickerInput::Down => {
                    if state.active_picker != ActivePicker::None && state.picker_move(1) {
                        if let Some(sel) = &state.picker_selected {
                            let mut stdout = std::io::stdout().lock();
                            let _ = stdout.write_all(&build_tsp_set_picker_selected(seq, sel));
                            let _ = stdout.flush();
                            seq += 1;
                        }
                    }
                }
                PickerInput::Char(ch) => {
                    if state.active_picker != ActivePicker::None {
                        state.picker_query.push(ch);
                        state.sync_picker_selection();
                        sync(state, &mut seq, &mut picker_mounted);
                    } else {
                        state.insert_char(ch);
                        let mut stdout = std::io::stdout().lock();
                        let _ = stdout.write_all(&build_tsp_set_editor(seq, state));
                        let _ = stdout.flush();
                        seq += 1;
                    }
                }
                PickerInput::Backspace => {
                    if state.active_picker != ActivePicker::None {
                        if state.picker_query.pop().is_some() {
                            state.sync_picker_selection();
                            sync(state, &mut seq, &mut picker_mounted);
                        }
                    } else if state.backspace() {
                        let mut stdout = std::io::stdout().lock();
                        let _ = stdout.write_all(&build_tsp_set_editor(seq, state));
                        let _ = stdout.flush();
                        seq += 1;
                    }
                }
                PickerInput::ClearLine => {
                    if state.active_picker != ActivePicker::None {
                        state.picker_query.clear();
                        state.sync_picker_selection();
                        sync(state, &mut seq, &mut picker_mounted);
                    } else {
                        state.clear_draft();
                        let mut stdout = std::io::stdout().lock();
                        let _ = stdout.write_all(&build_tsp_set_editor(seq, state));
                        let _ = stdout.flush();
                        seq += 1;
                    }
                }
                PickerInput::Tab => {
                    if state.active_picker == ActivePicker::Config {
                        let next = match state.config_tab {
                            ConfigTab::Harness => ConfigTab::Model,
                            ConfigTab::Model => ConfigTab::Memory,
                            ConfigTab::Memory => ConfigTab::Harness,
                        };
                        state.set_config_tab(next);
                        sync(state, &mut seq, &mut picker_mounted);
                    } else if state.active_picker == ActivePicker::None {
                        state.cycle_harness();
                        sync(state, &mut seq, &mut picker_mounted);
                    }
                }
                PickerInput::Enter => {
                    if state.active_picker != ActivePicker::None {
                        if let Some(sel) = state.picker_selected.clone() {
                            state.activate_picker_item(&sel);
                            sync(state, &mut seq, &mut picker_mounted);
                        }
                    } else {
                        return Ok(state.adhoc_choice());
                    }
                }
                PickerInput::Cancel => {
                    if state.active_picker != ActivePicker::None {
                        state.close_picker();
                        sync(state, &mut seq, &mut picker_mounted);
                    } else {
                        return Ok(PickChoice::Cancel);
                    }
                }
            }
        }
    }
}

fn render_cli_screen(state: &PickerState) -> String {
    let mut s = String::new();
    s.push_str("\x1b[2J\x1b[H");
    s.push_str("\r\n  \x1b[1;36md2\x1b[0m \x1b[2m·\x1b[0m \x1b[1mLaunchpad\x1b[0m\r\n");
    if !state.reason.is_empty() {
        s.push_str(&format!("  \x1b[2m{}\x1b[0m\r\n", state.reason));
    }
    s.push_str("  \x1b[2m────────────────────────────────────────────────────────────\x1b[0m\r\n");
    s.push_str(&format!(
        "  \x1b[2mAd-hoc:\x1b[0m  \x1b[36m{}\x1b[0m · \x1b[35m{}\x1b[0m · mem:\x1b[33m{}\x1b[0m · \x1b[2m{}\x1b[0m\r\n\r\n",
        state.harness,
        state.active_model(),
        state.memory,
        shorten_home(&state.cwd)
    ));

    let det = state.cli_detached();
    if det.is_empty() {
        s.push_str("  \x1b[2m(no detached profiles — all saved profiles are live)\x1b[0m\r\n");
    } else {
        for (idx, entry) in det.iter().enumerate() {
            let selected = idx == state.cli_selected;
            let num = if idx < 9 {
                format!("{}", idx + 1)
            } else {
                " ".to_owned()
            };
            if selected {
                s.push_str(&format!(
                    "  \x1b[1;36m▸\x1b[0m \x1b[7m [{}] {:<14} \x1b[0m \x1b[36m{:<8}\x1b[0m \x1b[33m{:<11}\x1b[0m \x1b[2m{}\x1b[0m\r\n",
                    num,
                    entry.name,
                    entry.harness,
                    entry.memory,
                    shorten_home(&entry.cwd)
                ));
            } else {
                s.push_str(&format!(
                    "    \x1b[2m[{}]\x1b[0m \x1b[1m{:<14}\x1b[0m  \x1b[36m{:<8}\x1b[0m \x1b[2m{:<11} {}\x1b[0m\r\n",
                    num,
                    entry.name,
                    entry.harness,
                    entry.memory,
                    shorten_home(&entry.cwd)
                ));
            }
        }
    }

    s.push_str("\r\n");
    let adhoc_selected = state.cli_selected == det.len();
    if adhoc_selected {
        s.push_str("  \x1b[1;36m▸\x1b[0m \x1b[7m [n] + New ad-hoc session \x1b[0m \x1b[2m(/d2 save <name> to keep)\x1b[0m\r\n");
    } else {
        s.push_str("    \x1b[2m[n]\x1b[0m \x1b[1m+ New ad-hoc session\x1b[0m \x1b[2m(/d2 save <name> to keep)\x1b[0m\r\n");
    }

    let live = state.cli_live();
    if !live.is_empty() {
        s.push_str("\r\n  \x1b[2mAlready open in another tab:\x1b[0m\r\n");
        for entry in live {
            s.push_str(&format!(
                "    \x1b[32m●\x1b[0m \x1b[2m{:<14}  {:<8} {:<11} {}\x1b[0m\r\n",
                entry.name,
                entry.harness,
                entry.memory,
                shorten_home(&entry.cwd)
            ));
        }
    }

    s.push_str("\r\n  \x1b[2m↑/↓ move · 1-9 jump · Enter open · n ad-hoc · h harness · M model · m memory · q cancel\x1b[0m\r\n");
    s
}

fn run_cli_picker(state: &mut PickerState) -> Result<PickChoice, String> {
    let _raw = PickerRawGuard::enter(std::io::stdin().as_raw_fd());
    let _alt = AltScreenGuard::enter();

    let draw = |st: &PickerState| -> Result<(), String> {
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(render_cli_screen(st).as_bytes())
            .and_then(|_| stdout.flush())
            .map_err(|e| format!("failed rendering picker: {e}"))
    };
    draw(state)?;

    let mut stdin = std::io::stdin().lock();
    let mut raw_buf = [0u8; 1024];
    let mut stream_buf: Vec<u8> = Vec::new();

    loop {
        let n = stdin
            .read(&mut raw_buf)
            .map_err(|e| format!("failed reading input: {e}"))?;
        if n == 0 {
            return Ok(PickChoice::Cancel);
        }
        stream_buf.extend_from_slice(&raw_buf[..n]);

        for ev in parse_picker_stream(&mut stream_buf) {
            match ev {
                PickerInput::Up => {
                    if state.cli_move_up() {
                        draw(state)?;
                    }
                }
                PickerInput::Down => {
                    if state.cli_move_down() {
                        draw(state)?;
                    }
                }
                PickerInput::Enter => return Ok(state.cli_confirm()),
                PickerInput::Char('k') | PickerInput::Char('K') => {
                    if state.cli_move_up() {
                        draw(state)?;
                    }
                }
                PickerInput::Char('j') | PickerInput::Char('J') => {
                    if state.cli_move_down() {
                        draw(state)?;
                    }
                }
                PickerInput::Char('h') | PickerInput::Char('H') | PickerInput::Tab => {
                    state.cycle_harness();
                    draw(state)?;
                }
                PickerInput::Char('M') => {
                    state.cycle_model();
                    draw(state)?;
                }
                PickerInput::Char('m') => {
                    state.cycle_memory();
                    draw(state)?;
                }
                PickerInput::Char('n') | PickerInput::Char('N') => {
                    return Ok(state.adhoc_choice());
                }
                PickerInput::Char('q') | PickerInput::Char('Q') | PickerInput::Cancel => {
                    return Ok(PickChoice::Cancel);
                }
                PickerInput::Char(ch) if ch.is_ascii_digit() && ch != '0' => {
                    if let Some(choice) = state.pick_digit(ch as u8) {
                        return Ok(choice);
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state() -> PickerState {
        PickerState {
            reason: "main is already open".to_owned(),
            cwd: "/home/bridge/ark".to_owned(),
            folders: vec!["/home/bridge/ark".into(), "/home/bridge".into()],
            profiles: vec![
                ProfileEntry {
                    name: "bob".into(),
                    harness: "omp".into(),
                    memory: "main".into(),
                    cwd: "/home/bridge/ark".into(),
                    live: false,
                    tern_pane: None,
                },
                ProfileEntry {
                    name: "main".into(),
                    harness: "omp".into(),
                    memory: "main".into(),
                    cwd: "/home/bridge/ark".into(),
                    live: true,
                    tern_pane: Some("6725918785545".into()),
                },
                ProfileEntry {
                    name: "sshbox".into(),
                    harness: "claude".into(),
                    memory: "main".into(),
                    cwd: "/home/bridge/ark".into(),
                    live: true,
                    tern_pane: None,
                },
            ],
            memories: vec!["main".into(), "researcher".into(), "scratch".into()],
            harness: "omp".into(),
            model_override: None,
            memory: "main".into(),
            draft_units: Vec::new(),
            draft_cursor: 0,
            active_picker: ActivePicker::None,
            config_tab: ConfigTab::Harness,
            picker_query: String::new(),
            picker_selected: None,
            cli_selected: 0,
        }
    }

    #[test]
    fn profile_clicks_resume_focus_or_disable() {
        let st = sample_state();
        assert_eq!(
            st.profile_choice("bob"),
            Some(PickChoice::Profile {
                name: "bob".into(),
                prompt: None
            })
        );
        assert_eq!(
            st.profile_choice("main"),
            Some(PickChoice::FocusPane {
                name: "main".into(),
                pane_id: "6725918785545".into()
            })
        );
        // Live outside Tern cannot be picked
        assert_eq!(st.profile_choice("sshbox"), None);
    }

    #[test]
    fn config_picker_tabs_and_folder_selection() {
        let mut st = sample_state();
        st.open_picker(ActivePicker::Config);
        assert_eq!(st.config_tab, ConfigTab::Harness);
        st.activate_picker_item("claude");
        assert_eq!(st.harness, "claude");
        assert_eq!(st.active_picker, ActivePicker::None);

        st.open_picker(ActivePicker::Config);
        st.set_config_tab(ConfigTab::Model);
        st.activate_picker_item("sonnet");
        assert_eq!(st.model_override.as_deref(), Some("sonnet"));
        assert_eq!(st.selector_label(), "claude · sonnet");
        // Picking the harness's default model clears model_override (omits --model)
        let def_claude = resolve_default_model("claude");
        st.set_model(&def_claude);
        assert_eq!(st.model_override, None);
        assert_eq!(st.active_model(), def_claude);
        assert_ne!(st.active_model(), "default");

        st.open_picker(ActivePicker::Folder);
        st.activate_picker_item("/home/bridge");
        assert_eq!(st.cwd, "/home/bridge");
    }

    #[test]
    fn renders_omp_clone_composer_and_tabbed_native_picker() {
        let mut st = sample_state();
        let init = String::from_utf8(build_tsp_open_and_initial_frame(&st)).unwrap();
        assert!(init.contains("\"What are we cooking?\""));
        assert!(init.contains("\"composerPart\":\"composer\""));
        assert!(init.contains("\"click\":\"open:config\""));
        assert!(init.contains("\"click\":\"open:folder\""));
        assert!(init.contains("\"click\":\"profile:bob\""));
        assert!(init.contains("\"click\":\"profile:main\""));
        assert!(!init.contains("\"click\":\"profile:sshbox\""));

        st.open_picker(ActivePicker::Config);
        let (frame, mounted) = build_tsp_sync_frame(2, &st, false);
        assert!(mounted);
        let s = String::from_utf8(frame).unwrap();
        assert!(s.contains("\"k\":\"picker\""));
        assert!(s.contains("\"anchor\":\"composer\""));
        assert!(s.contains("\"tabs\""));
        assert!(s.contains("\"Session Settings\""));
        assert!(s.contains("\"items\":[{"));
        assert!(init.contains("\"role\":\"omp.editor\""));
        assert!(init.contains("\"role\":\"omp.composer.bar\""));
        assert!(init.contains("\"role\":\"omp.composer.model\""));
        assert!(init.contains("\"role\":\"omp.composer.send\""));
    }
}
