use serde_json::Value;

use crate::harness;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlashCmd {
    SwitchHarness(String),
    SwitchSession(String),
    NewSession {
        name: String,
        harness: Option<String>,
        memory: Option<String>,
    },
    SaveSession(String),
    SetMemory(String),
    Reload,
    Roll,
    Fresh,
    List,
    Status,
    Help,
    Error(String),
}

/// Parses an in-session `/d2 ...` command string.
/// Returns `None` if `text` is not a `/d2` command.
pub fn parse_slash(text: &str) -> Option<SlashCmd> {
    let trimmed = text.trim();
    let rest = if trimmed == "/d2" {
        ""
    } else if let Some(after) = trimmed.strip_prefix("/d2 ") {
        after.trim()
    } else {
        trimmed.strip_prefix("/d2\t")?.trim()
    };

    if rest.is_empty() || rest == "help" || rest == "-h" || rest == "--help" {
        return Some(SlashCmd::Help);
    }

    let parts: Vec<&str> = rest.split_whitespace().collect();
    match parts[0] {
        "ls" | "list" => Some(SlashCmd::List),
        "status" | "st" => Some(SlashCmd::Status),
        "reload" | "restart" | "refresh" => Some(SlashCmd::Reload),
        "roll" | "rollover" => Some(SlashCmd::Roll),
        "fresh" => Some(SlashCmd::Fresh),
        "h" | "harness" | "switch" => match parts.get(1) {
            Some(h) => Some(SlashCmd::SwitchHarness((*h).to_owned())),
            None => Some(SlashCmd::Error("usage: /d2 h <harness>".to_owned())),
        },
        "s" | "session" | "use" => match parts.get(1) {
            Some(name) => Some(SlashCmd::SwitchSession((*name).to_owned())),
            None => Some(SlashCmd::Error("usage: /d2 s <profile>".to_owned())),
        },
        "save" => match parts.get(1) {
            Some(name) => Some(SlashCmd::SaveSession((*name).to_owned())),
            None => Some(SlashCmd::Error("usage: /d2 save <profile>".to_owned())),
        },
        "mem" | "memory" => match parts.get(1) {
            Some(mem) => Some(SlashCmd::SetMemory((*mem).to_owned())),
            None => Some(SlashCmd::Error("usage: /d2 mem <memory>".to_owned())),
        },
        "new" => parse_new_args(&parts[1..]),
        tok if parts.len() == 1 && harness::is_known_harness(tok) => {
            Some(SlashCmd::SwitchHarness(tok.to_owned()))
        }
        tok if parts.len() == 1 => Some(SlashCmd::SwitchSession(tok.to_owned())),
        other => Some(SlashCmd::Error(format!(
            "unknown /d2 command '{other}' (try /d2 help)"
        ))),
    }
}

fn parse_new_args(args: &[&str]) -> Option<SlashCmd> {
    let mut name: Option<String> = None;
    let mut h: Option<String> = None;
    let mut mem: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "-H" | "--harness" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Some(SlashCmd::Error("missing value for --harness".to_owned()));
                };
                h = Some((*val).to_owned());
            }
            "-m" | "--memory" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Some(SlashCmd::Error("missing value for --memory".to_owned()));
                };
                mem = Some((*val).to_owned());
            }
            v if v.starts_with('-') => {
                return Some(SlashCmd::Error(format!("unknown /d2 new flag '{v}'")));
            }
            v => {
                if name.is_none() {
                    name = Some(v.to_owned());
                } else {
                    return Some(SlashCmd::Error(
                        "usage: /d2 new <profile> [-H <harness>] [-m <memory>]".to_owned(),
                    ));
                }
            }
        }
        i += 1;
    }
    match name {
        Some(n) => Some(SlashCmd::NewSession {
            name: n,
            harness: h,
            memory: mem,
        }),
        None => Some(SlashCmd::Error(
            "usage: /d2 new <profile> [-H <harness>] [-m <memory>]".to_owned(),
        )),
    }
}

pub struct FilterOutput {
    pub forward: Vec<u8>,
    pub echo: Vec<u8>,
    pub commands: Vec<SlashCmd>,
}

impl FilterOutput {
    fn new() -> Self {
        Self {
            forward: Vec::new(),
            echo: Vec::new(),
            commands: Vec::new(),
        }
    }
}

/// Universal stdin filter for `/d2 ...` slash commands.
/// - In Tern TSP mode: intercepts `/d2 ...` from programmatic `ev: "send"` frames,
///   `ev: "action"` (`act: "submit"`) frames, and unmodified Enter keys submitted
///   after TSP `ev: "edit"` / `ev: "change"` / `ev: "input"` updates.
/// - In plain CLI/Rex/SSH mode: intercepts only lines starting with `/d2 ` or `/d2\r`.
///
/// All other bytes pass through unmodified.
pub enum StdinFilter {
    Tern(TernStdinFilter),
    Cli(CliStdinFilter),
}

impl StdinFilter {
    pub fn new(mode: harness::Mode) -> Self {
        match mode {
            harness::Mode::Tern => Self::Tern(TernStdinFilter::default()),
            harness::Mode::Cli => Self::Cli(CliStdinFilter::new()),
        }
    }

    pub fn reset(&mut self) {
        match self {
            Self::Tern(f) => f.reset(),
            Self::Cli(f) => f.state = CliState::LineStart,
        }
    }

    pub fn observed_editor(&self) -> Option<(&str, &str, &[u16])> {
        match self {
            Self::Tern(f) => f.observed_editor(),
            Self::Cli(_) => None,
        }
    }

    pub fn sync_editor(&mut self, sync: harness::EditorSync) {
        if let Self::Tern(f) = self {
            f.sync_editor(sync);
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> FilterOutput {
        match self {
            Self::Tern(f) => f.feed(bytes),
            Self::Cli(f) => f.feed(bytes),
        }
    }
}

#[derive(Clone, Debug)]
struct EditorShadow {
    sf: Option<String>,
    id: String,
    units: Vec<u16>,
}

impl EditorShadow {
    fn text(&self) -> String {
        String::from_utf16_lossy(&self.units)
    }

    fn clear_edit_frame(&self) -> Option<Vec<u8>> {
        let len = self.units.len();
        if len == 0 {
            return None;
        }
        let mut obj = serde_json::Map::new();
        obj.insert("ev".to_owned(), Value::String("edit".to_owned()));
        if let Some(sf) = &self.sf {
            obj.insert("sf".to_owned(), Value::String(sf.clone()));
        }
        obj.insert("id".to_owned(), Value::String(self.id.clone()));
        obj.insert("from".to_owned(), Value::from(0));
        obj.insert("to".to_owned(), Value::from(len));
        obj.insert("text".to_owned(), Value::String(String::new()));
        obj.insert("cursor".to_owned(), Value::from(0));
        obj.insert("len".to_owned(), Value::from(len));
        let mut frame = Vec::with_capacity(96);
        frame.extend_from_slice(TSP_EVENT_PREFIX);
        frame.extend_from_slice(Value::Object(obj).to_string().as_bytes());
        frame.extend_from_slice(b"\x1b\\");
        Some(frame)
    }
}

#[derive(Default)]
pub struct TernStdinFilter {
    buf: Vec<u8>,
    in_apc: bool,
    shadow: Option<EditorShadow>,
}

const TSP_EVENT_PREFIX: &[u8] = b"\x1b_tsp;e;";

const ENTER_SEQS: &[&[u8]] = &[
    b"\r",
    b"\n",
    b"\x1b[13u",
    b"\x1b[13;1u",
    b"\x1b[13;1:1u",
    b"\x1b[13;;13u",
    b"\x1b[13;1;13u",
    b"\x1b[13;1:1;13u",
    b"\x1b[27;1;13~",
];

impl TernStdinFilter {
    pub fn reset(&mut self) {
        self.buf.clear();
        self.in_apc = false;
        self.shadow = None;
    }

    pub fn observed_editor(&self) -> Option<(&str, &str, &[u16])> {
        let shadow = self.shadow.as_ref()?;
        let sf = shadow.sf.as_deref()?;
        Some((sf, shadow.id.as_str(), &shadow.units))
    }

    pub fn sync_editor(&mut self, sync: harness::EditorSync) {
        match sync {
            harness::EditorSync::Update { sf, id, units } => {
                self.shadow = Some(EditorShadow {
                    sf: Some(sf),
                    id,
                    units,
                });
            }
            harness::EditorSync::Clear => {
                self.shadow = None;
            }
        }
    }

    fn pending_d2_command(&self) -> Option<SlashCmd> {
        let shadow = self.shadow.as_ref()?;
        parse_slash(&shadow.text())
    }

    fn handle_tsp_frame(&mut self, frame: &[u8], out: &mut FilterOutput) {
        let Some(payload) = frame
            .strip_prefix(TSP_EVENT_PREFIX)
            .and_then(|s| s.strip_suffix(b"\x1b\\"))
        else {
            out.forward.extend_from_slice(frame);
            return;
        };
        let Ok(val) = serde_json::from_slice::<Value>(payload) else {
            out.forward.extend_from_slice(frame);
            return;
        };
        let ev = val.get("ev").and_then(Value::as_str).unwrap_or("");
        match ev {
            "send" => {
                if let Some(text) = val.get("text").and_then(Value::as_str)
                    && let Some(cmd) = parse_slash(text)
                {
                    self.shadow = None;
                    out.commands.push(cmd);
                    return;
                }
                self.shadow = None;
                out.forward.extend_from_slice(frame);
            }
            "edit" => {
                self.apply_edit_event(&val);
                out.forward.extend_from_slice(frame);
            }
            "change" | "input" => {
                self.apply_value_event(&val);
                out.forward.extend_from_slice(frame);
            }
            "undo" => {
                self.shadow = None;
                out.forward.extend_from_slice(frame);
            }
            "action" if val.get("act").and_then(Value::as_str) == Some("submit") => {
                if let Some((cmd, from_shadow)) = self.extract_submit_d2(&val) {
                    if from_shadow
                        && let Some(shadow) = self.shadow.as_ref()
                        && let Some(clear) = shadow.clear_edit_frame()
                    {
                        out.forward.extend_from_slice(&clear);
                    }
                    self.shadow = None;
                    out.commands.push(cmd);
                    return;
                }
                self.shadow = None;
                out.forward.extend_from_slice(frame);
            }
            _ => {
                out.forward.extend_from_slice(frame);
            }
        }
    }

    fn apply_edit_event(&mut self, val: &Value) {
        let Some(id) = val.get("id").and_then(Value::as_str) else {
            return;
        };
        let sf = val.get("sf").and_then(Value::as_str).map(str::to_owned);
        let Some(from) = val.get("from").and_then(Value::as_u64).map(|n| n as usize) else {
            return;
        };
        let Some(to) = val.get("to").and_then(Value::as_u64).map(|n| n as usize) else {
            return;
        };
        let Some(len) = val.get("len").and_then(Value::as_u64).map(|n| n as usize) else {
            return;
        };
        let Some(text) = val.get("text").and_then(Value::as_str) else {
            return;
        };
        let inserted: Vec<u16> = text.encode_utf16().collect();

        if from == to && inserted.is_empty() {
            // Cursor-only move: keep shadow if it still matches.
            if let Some(shadow) = self.shadow.as_ref()
                && (shadow.id != id || shadow.sf != sf || shadow.units.len() != len)
            {
                self.shadow = None;
            }
            return;
        }

        if from == 0 && to == len {
            self.shadow = Some(EditorShadow {
                sf,
                id: id.to_owned(),
                units: inserted,
            });
            return;
        }

        if let Some(shadow) = self.shadow.as_mut()
            && shadow.id == id
            && shadow.sf == sf
            && shadow.units.len() == len
            && from <= to
            && to <= len
        {
            shadow.units.splice(from..to, inserted);
            return;
        }

        self.shadow = None;
    }

    fn apply_value_event(&mut self, val: &Value) {
        let Some(id) = val.get("id").and_then(Value::as_str) else {
            return;
        };
        let text = val
            .get("text")
            .and_then(Value::as_str)
            .or_else(|| val.get("value").and_then(Value::as_str));
        let Some(text) = text else {
            return;
        };
        let sf = val.get("sf").and_then(Value::as_str).map(str::to_owned);
        self.shadow = Some(EditorShadow {
            sf,
            id: id.to_owned(),
            units: text.encode_utf16().collect(),
        });
    }

    fn extract_submit_d2(&self, val: &Value) -> Option<(SlashCmd, bool)> {
        if let Some(v) = val.get("value").and_then(Value::as_str)
            && let Some(cmd) = parse_slash(v)
        {
            return Some((cmd, false));
        }
        if let Some(obj) = val.get("values").and_then(Value::as_object) {
            for v in obj.values() {
                if let Some(s) = v.as_str()
                    && let Some(cmd) = parse_slash(s)
                {
                    return Some((cmd, false));
                }
            }
        }
        let shadow = self.shadow.as_ref()?;
        let ev_sf = val.get("sf").and_then(Value::as_str);
        if let (Some(a), Some(b)) = (shadow.sf.as_deref(), ev_sf)
            && a != b
        {
            return None;
        }
        parse_slash(&shadow.text()).map(|cmd| (cmd, true))
    }

    fn process_non_apc(&mut self, chunk: &[u8], out: &mut FilterOutput) {
        let mut slice = chunk;
        while !slice.is_empty() {
            if let Some(cmd) = self.pending_d2_command() {
                if let Some((pos, seq_len)) = find_first_enter(slice) {
                    if pos > 0 {
                        out.forward.extend_from_slice(&slice[..pos]);
                    }
                    if let Some(shadow) = self.shadow.as_ref()
                        && let Some(clear) = shadow.clear_edit_frame()
                    {
                        out.forward.extend_from_slice(&clear);
                    }
                    self.shadow = None;
                    out.commands.push(cmd);
                    slice = &slice[pos + seq_len..];
                    continue;
                }
                if slice.contains(&0x03) || slice.contains(&0x15) {
                    self.shadow = None;
                }
                out.forward.extend_from_slice(slice);
                break;
            }

            if self.shadow.is_some()
                && (find_first_enter(slice).is_some()
                    || slice.contains(&0x03)
                    || slice.contains(&0x15))
            {
                self.shadow = None;
            }
            out.forward.extend_from_slice(slice);
            break;
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> FilterOutput {
        let mut out = FilterOutput::new();
        self.buf.extend_from_slice(bytes);

        loop {
            if self.in_apc {
                if let Some(end) = find_subslice(&self.buf, b"\x1b\\") {
                    let frame: Vec<u8> = self.buf.drain(..end + 2).collect();
                    self.in_apc = false;
                    self.handle_tsp_frame(&frame, &mut out);
                    continue;
                }
                if self.buf.len() > 256 * 1024 {
                    out.forward.extend_from_slice(&self.buf);
                    self.buf.clear();
                    self.in_apc = false;
                }
                break;
            }

            if let Some(pos) = find_subslice(&self.buf, TSP_EVENT_PREFIX) {
                if pos > 0 {
                    let before: Vec<u8> = self.buf.drain(..pos).collect();
                    self.process_non_apc(&before, &mut out);
                }
                self.in_apc = true;
                continue;
            }

            let mut keep = trailing_prefix_len(&self.buf, TSP_EVENT_PREFIX);
            if self.pending_d2_command().is_some() {
                for seq in ENTER_SEQS {
                    keep = keep.max(trailing_prefix_len(&self.buf, seq));
                }
            }
            let flush = self.buf.len().saturating_sub(keep);
            if flush > 0 {
                let chunk: Vec<u8> = self.buf.drain(..flush).collect();
                self.process_non_apc(&chunk, &mut out);
            }
            break;
        }

        out
    }
}

fn find_first_enter(haystack: &[u8]) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for seq in ENTER_SEQS {
        if let Some(pos) = find_subslice(haystack, seq) {
            match best {
                Some((best_pos, best_len))
                    if best_pos < pos || (best_pos == pos && best_len >= seq.len()) => {}
                _ => best = Some((pos, seq.len())),
            }
        }
    }
    best
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CliState {
    LineStart,
    MidLine,
    Prefix(Vec<u8>),
    Capturing(Vec<u8>),
}

pub struct CliStdinFilter {
    state: CliState,
}

impl CliStdinFilter {
    pub fn new() -> Self {
        Self {
            state: CliState::LineStart,
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> FilterOutput {
        let mut out = FilterOutput::new();
        for &b in bytes {
            let state = std::mem::replace(&mut self.state, CliState::MidLine);
            match state {
                CliState::LineStart => {
                    if b == b'/' {
                        self.state = CliState::Prefix(vec![b'/']);
                    } else {
                        out.forward.push(b);
                        self.state = if matches!(b, b'\r' | b'\n' | 0x03 | 0x15) {
                            CliState::LineStart
                        } else {
                            CliState::MidLine
                        };
                    }
                }
                CliState::MidLine => {
                    out.forward.push(b);
                    self.state = if matches!(b, b'\r' | b'\n' | 0x03 | 0x15) {
                        CliState::LineStart
                    } else {
                        CliState::MidLine
                    };
                }
                CliState::Prefix(mut buf) => match (buf.as_slice(), b) {
                    (b"/", b'd') => {
                        buf.push(b'd');
                        self.state = CliState::Prefix(buf);
                    }
                    (b"/d", b'2') => {
                        buf.push(b'2');
                        self.state = CliState::Prefix(buf);
                    }
                    (b"/d2", b' ') => {
                        buf.push(b' ');
                        out.echo.extend_from_slice(b"\r\x1b[2K/d2 ");
                        self.state = CliState::Capturing(buf);
                    }
                    (b"/d2", b'\r' | b'\n') => {
                        out.commands.push(SlashCmd::Help);
                        self.state = CliState::LineStart;
                    }
                    (_, 0x7f | 0x08) => {
                        buf.pop();
                        self.state = if buf.is_empty() {
                            CliState::LineStart
                        } else {
                            CliState::Prefix(buf)
                        };
                    }
                    (_, 0x03 | 0x1b | 0x15) => {
                        self.state = CliState::LineStart;
                    }
                    _ => {
                        out.forward.extend_from_slice(&buf);
                        out.forward.push(b);
                        self.state = if matches!(b, b'\r' | b'\n') {
                            CliState::LineStart
                        } else {
                            CliState::MidLine
                        };
                    }
                },
                CliState::Capturing(mut buf) => match b {
                    b'\r' | b'\n' => {
                        out.echo.extend_from_slice(b"\r\x1b[2K");
                        let text = String::from_utf8_lossy(&buf).into_owned();
                        if let Some(cmd) = parse_slash(&text) {
                            out.commands.push(cmd);
                        }
                        self.state = CliState::LineStart;
                    }
                    0x03 | 0x1b => {
                        out.echo.extend_from_slice(b"\r\x1b[2K");
                        self.state = CliState::LineStart;
                    }
                    0x15 => {
                        buf.truncate(4);
                        out.echo.extend_from_slice(b"\r\x1b[2K/d2 ");
                        self.state = CliState::Capturing(buf);
                    }
                    0x7f | 0x08 => {
                        if buf.len() > 3 {
                            buf.pop();
                            out.echo.extend_from_slice(b"\x08 \x08");
                            self.state = CliState::Capturing(buf);
                        } else {
                            out.echo.extend_from_slice(b"\r\x1b[2K");
                            self.state = CliState::LineStart;
                        }
                    }
                    c if (0x20..0x7f).contains(&c) => {
                        buf.push(c);
                        out.echo.push(c);
                        self.state = CliState::Capturing(buf);
                    }
                    _ => {
                        self.state = CliState::Capturing(buf);
                    }
                },
            }
        }
        out
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn trailing_prefix_len(buf: &[u8], needle: &[u8]) -> usize {
    let max_k = buf.len().min(needle.len().saturating_sub(1));
    for k in (1..=max_k).rev() {
        if buf[buf.len() - k..] == needle[..k] {
            return k;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_profile_and_harness_slash_commands() {
        assert_eq!(
            parse_slash("/d2 claude"),
            Some(SlashCmd::SwitchHarness("claude".into()))
        );
        assert_eq!(
            parse_slash("/d2 research"),
            Some(SlashCmd::SwitchSession("research".into()))
        );
        assert_eq!(
            parse_slash("/d2 main"),
            Some(SlashCmd::SwitchSession("main".into()))
        );
        assert_eq!(
            parse_slash("/d2 save chute"),
            Some(SlashCmd::SaveSession("chute".into()))
        );
        assert_eq!(
            parse_slash("/d2 mem researcher"),
            Some(SlashCmd::SetMemory("researcher".into()))
        );
        assert_eq!(
            parse_slash("/d2 new research -H claude -m researcher"),
            Some(SlashCmd::NewSession {
                name: "research".into(),
                harness: Some("claude".into()),
                memory: Some("researcher".into()),
            })
        );
        assert_eq!(parse_slash("/d2 ls"), Some(SlashCmd::List));
        assert_eq!(parse_slash("/d2 reload"), Some(SlashCmd::Reload));
        assert_eq!(parse_slash("/d2 restart"), Some(SlashCmd::Reload));
        assert_eq!(parse_slash("/d2 refresh"), Some(SlashCmd::Reload));
        assert_eq!(parse_slash("/d2 fresh"), Some(SlashCmd::Fresh));
        assert_eq!(parse_slash("/dose evil"), None);
    }

    #[test]
    fn tern_filter_swallows_only_d2_send_events() {
        let mut f = TernStdinFilter::default();
        let normal = b"\x1b_tsp;e;{\"ev\":\"send\",\"text\":\"hello\"}\x1b\\";
        let o1 = f.feed(normal);
        assert_eq!(o1.forward, normal);
        assert!(o1.commands.is_empty());

        let d2_part1 = b"\x1b_tsp;e;{\"ev\":\"send\",\"text\":\"/d2 res";
        let d2_part2 = b"earch\"}\x1b\\tail";
        let o2 = f.feed(d2_part1);
        assert!(o2.forward.is_empty());
        assert!(o2.commands.is_empty());
        let o3 = f.feed(d2_part2);
        assert_eq!(o3.forward, b"tail");
        assert_eq!(
            o3.commands,
            vec![SlashCmd::SwitchSession("research".into())]
        );
    }

    #[test]
    fn tern_filter_intercepts_tsp_edit_plus_enter_and_submit() {
        let mut f = TernStdinFilter::default();
        let e1 = b"\x1b_tsp;e;{\"ev\":\"edit\",\"sf\":\"s1\",\"id\":\"ed\",\"from\":0,\"to\":0,\"text\":\"/d2 clau\",\"cursor\":8,\"len\":0}\x1b\\";
        let e2 = b"\x1b_tsp;e;{\"ev\":\"edit\",\"sf\":\"s1\",\"id\":\"ed\",\"from\":8,\"to\":8,\"text\":\"de\",\"cursor\":10,\"len\":8}\x1b\\";
        let o1 = f.feed(e1);
        assert_eq!(o1.forward, e1);
        assert!(o1.commands.is_empty());
        let o2 = f.feed(e2);
        assert_eq!(o2.forward, e2);
        assert!(o2.commands.is_empty());

        // Split Kitty Enter sequence across two chunks.
        let o3 = f.feed(b"\x1b[13");
        assert!(o3.forward.is_empty());
        assert!(o3.commands.is_empty());
        let o4 = f.feed(b"u");
        assert_eq!(o4.commands, vec![SlashCmd::SwitchHarness("claude".into())]);
        assert!(!o4.forward.contains(&b'\r'));
        assert!(String::from_utf8_lossy(&o4.forward).contains("\"from\":0,\"id\":\"ed\",\"len\":10,\"sf\":\"s1\",\"text\":\"\",\"to\":10"));

        // Action submit on tracked editor also intercepts.
        let _ = f.feed(b"\x1b_tsp;e;{\"ev\":\"edit\",\"sf\":\"s1\",\"id\":\"ed\",\"from\":0,\"to\":0,\"text\":\"/d2 ls\",\"cursor\":6,\"len\":0}\x1b\\");
        let o5 = f.feed(b"\x1b_tsp;e;{\"ev\":\"action\",\"sf\":\"s1\",\"id\":\"btn\",\"act\":\"submit\"}\x1b\\");
        assert_eq!(o5.commands, vec![SlashCmd::List]);
        assert!(!String::from_utf8_lossy(&o5.forward).contains("\"act\":\"submit\""));

        // Normal prompts pass Enter through untouched.
        let _ = f.feed(b"\x1b_tsp;e;{\"ev\":\"edit\",\"sf\":\"s1\",\"id\":\"ed\",\"from\":0,\"to\":0,\"text\":\"hello\",\"cursor\":5,\"len\":0}\x1b\\");
        let o6 = f.feed(b"\r");
        assert_eq!(o6.forward, b"\r");
        assert!(o6.commands.is_empty());

        // Shift+Enter (\x1b[13;2u) is NOT intercepted.
        let _ = f.feed(b"\x1b_tsp;e;{\"ev\":\"edit\",\"sf\":\"s1\",\"id\":\"ed\",\"from\":0,\"to\":0,\"text\":\"/d2 claude\",\"cursor\":10,\"len\":0}\x1b\\");
        let o7 = f.feed(b"\x1b[13;2u");
        assert_eq!(o7.forward, b"\x1b[13;2u");
        assert!(o7.commands.is_empty());
    }

    #[test]
    fn cli_filter_passes_other_slash_commands_and_captures_d2() {
        let mut f = CliStdinFilter::new();
        let o1 = f.feed(b"/dose evil\r");
        assert_eq!(o1.forward, b"/dose evil\r");
        assert!(o1.commands.is_empty());

        let o2 = f.feed(b"/d2 save main\r");
        assert!(o2.forward.is_empty());
        assert_eq!(o2.commands, vec![SlashCmd::SaveSession("main".into())]);
    }

    #[test]
    fn tern_filter_intercepts_synced_editor_text_on_enter() {
        let mut f = TernStdinFilter::default();
        f.sync_editor(harness::EditorSync::Update {
            sf: "s1".to_owned(),
            id: "ed".to_owned(),
            units: "/d2 agy".encode_utf16().collect(),
        });
        let out = f.feed(b"\r");
        assert_eq!(out.commands, vec![SlashCmd::SwitchHarness("agy".into())]);
        assert!(!out.forward.contains(&b'\r'));
        assert!(
            String::from_utf8_lossy(&out.forward)
                .contains("\"from\":0,\"id\":\"ed\",\"len\":7,\"sf\":\"s1\",\"text\":\"\",\"to\":7")
        );
    }
}
