use std::env;

pub const KNOWN_HARNESSES: &[&str] = &["omp", "claude", "codex", "agy", "vibe"];

pub fn is_known_harness(name: &str) -> bool {
    KNOWN_HARNESSES.contains(&name)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Tern,
    Cli,
}

impl Mode {
    pub fn detect() -> Self {
        let is_tern_prog = env::var("TERM_PROGRAM")
            .map(|v| v.eq_ignore_ascii_case("tern"))
            .unwrap_or(false);
        let has_tern_pane = env::var("TERN_PANE")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        if is_tern_prog || has_tern_pane {
            Self::Tern
        } else {
            Self::Cli
        }
    }
}

/// Builds the exact unmodified command for the target harness in either
/// Tern (native TSP / `tern acp`) or plain CLI mode.
pub fn build_command(
    harness: &str,
    mode: Mode,
    resume_id: Option<&str>,
    handoff_file: Option<&std::path::Path>,
    handoff_text: Option<&str>,
    extra_args: &[String],
) -> (String, Vec<String>) {
    let has_resume = extra_args.iter().any(|a| {
        matches!(a.as_str(), "--resume" | "-r" | "--continue" | "-c") || a.starts_with("--resume=")
    });
    let resume = if has_resume { None } else { resume_id };

    match (harness, mode) {
        ("omp", _) => {
            let mut args = Vec::new();
            if let Some(id) = resume {
                args.push("--resume".to_owned());
                args.push(id.to_owned());
            }
            if let Some(file) = handoff_file {
                args.push("--append-system-prompt".to_owned());
                args.push(file.to_string_lossy().into_owned());
            }
            args.extend(extra_args.iter().cloned());
            ("omp".to_owned(), args)
        }
        ("claude" | "codex" | "agy", Mode::Tern) => {
            let mut args = vec!["acp".to_owned(), format!("--typed={harness}")];
            if let Some(id) = resume {
                args.push("--resume".to_owned());
                args.push(id.to_owned());
            }
            if harness == "claude"
                && let Some(text) = handoff_text
            {
                args.push("--append-system-prompt".to_owned());
                args.push(text.to_owned());
            }
            args.extend(extra_args.iter().cloned());
            ("tern".to_owned(), args)
        }
        ("codex", Mode::Cli) => {
            let mut args = Vec::new();
            if let Some(id) = resume {
                args.push("resume".to_owned());
                args.push(id.to_owned());
            }
            args.extend(extra_args.iter().cloned());
            ("codex".to_owned(), args)
        }
        ("claude" | "agy" | "vibe", Mode::Cli) => {
            let mut args = Vec::new();
            if let Some(id) = resume {
                args.push("--resume".to_owned());
                args.push(id.to_owned());
            }
            if harness == "claude"
                && let Some(text) = handoff_text
            {
                args.push("--append-system-prompt".to_owned());
                args.push(text.to_owned());
            }
            args.extend(extra_args.iter().cloned());
            (harness.to_owned(), args)
        }
        (other, Mode::Tern) => {
            let mut args = vec!["acp".to_owned(), other.to_owned()];
            if let Some(id) = resume {
                args.push("--resume".to_owned());
                args.push(id.to_owned());
            }
            args.extend(extra_args.iter().cloned());
            ("tern".to_owned(), args)
        }
        (other, Mode::Cli) => (other.to_owned(), extra_args.to_vec()),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TapEvent {
    SessionId { harness: String, id: String },
}

/// Passive, read-only byte tap over child stdout.
///
/// Never mutates or delays output bytes; only observes:
/// - `OSC 1337;SetUserVar=omp_session_file=<b64>`
/// - `OSC 1337;SetUserVar=tern_acp_session=<b64>` (`<agent>:<id>`)
/// - `\x1b_tsp;o;{..."id":"..."}` / `\x1b_tsp;c;{..."id":"..."}` so a killed
///   child's surface can be closed cleanly before hot-swapping to another harness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorSync {
    Update {
        sf: String,
        id: String,
        units: Vec<u16>,
    },
    Clear,
}

#[derive(Clone, Debug)]
struct TrackedEditor {
    sf: String,
    id: String,
    sendable: bool,
    units: Vec<u16>,
}

#[derive(Default)]
pub struct PassiveTap {
    buf: Vec<u8>,
    open_surface: Option<String>,
    editors: Vec<TrackedEditor>,
    focused_editor: Option<(String, String)>,
    editor_dirty: bool,
    chunked_frames: std::collections::HashMap<String, Vec<u8>>,
}

const MAX_BUF: usize = 512 * 1024;
const OSC_PREFIX: &[u8] = b"\x1b]1337;SetUserVar=";
const TSP_OPEN_PREFIX: &[u8] = b"\x1b_tsp;o;";
const TSP_CLOSE_PREFIX: &[u8] = b"\x1b_tsp;c;";
const TSP_EXIT_PREFIX: &[u8] = b"\x1b_tsp;x;";
const TSP_FRAME_PREFIX: &[u8] = b"\x1b_tsp;f;";

impl PassiveTap {
    pub fn open_surface(&self) -> Option<&str> {
        self.open_surface.as_deref()
    }

    /// Returns `(sf, id)` of the most recently seen sendable TSP editor node.
    pub fn sendable_editor(&self) -> Option<(&str, &str)> {
        self.editors
            .iter()
            .rev()
            .find(|e| e.sendable)
            .map(|e| (e.sf.as_str(), e.id.as_str()))
    }

    /// Records an editor (and its latest UTF-16 buffer) observed from inbound TSP
    /// `edit`/`change`/`input` events so outbound `focus`/`set` frames never clobber it.
    pub fn note_editor(&mut self, sf: &str, id: &str, units: &[u16]) {
        if let Some(existing) = self.editors.iter_mut().find(|e| e.sf == sf && e.id == id) {
            existing.sendable = true;
            existing.units.clear();
            existing.units.extend_from_slice(units);
            return;
        }
        self.editors.push(TrackedEditor {
            sf: sf.to_owned(),
            id: id.to_owned(),
            sendable: true,
            units: units.to_vec(),
        });
    }

    /// Returns the latest active composer/editor text change observed from outbound
    /// TSP `f` frames so `TernStdinFilter` stays synced with plain PTY typing.
    pub fn take_editor_sync(&mut self) -> Option<EditorSync> {
        if !self.editor_dirty {
            return None;
        }
        self.editor_dirty = false;
        let active = self
            .focused_editor
            .as_ref()
            .and_then(|(sf, id)| self.editors.iter().find(|e| &e.sf == sf && &e.id == id))
            .or_else(|| self.editors.iter().rev().find(|e| e.sendable))
            .or_else(|| (self.editors.len() == 1).then(|| &self.editors[0]));
        match active {
            Some(ed) => Some(EditorSync::Update {
                sf: ed.sf.clone(),
                id: ed.id.clone(),
                units: ed.units.clone(),
            }),
            None => Some(EditorSync::Clear),
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) -> Vec<TapEvent> {
        self.buf.extend_from_slice(chunk);
        if self.buf.len() > MAX_BUF {
            let drain = self.buf.len() - MAX_BUF;
            self.buf.drain(..drain);
        }

        let mut events = Vec::new();
        let mut cursor = 0;

        while cursor < self.buf.len() {
            let Some(esc_rel) = self.buf[cursor..].iter().position(|&b| b == 0x1b) else {
                self.buf.clear();
                return events;
            };
            let esc = cursor + esc_rel;
            let rest = &self.buf[esc..];

            if rest.len() < 2 {
                self.buf.drain(..esc);
                return events;
            }

            if rest.starts_with(OSC_PREFIX) {
                if let Some((payload_end, next_pos)) = find_osc_end(&rest[OSC_PREFIX.len()..]) {
                    let payload = &rest[OSC_PREFIX.len()..OSC_PREFIX.len() + payload_end];
                    if let Some(ev) = parse_user_var(payload) {
                        events.push(ev);
                    }
                    cursor = esc + OSC_PREFIX.len() + next_pos;
                    continue;
                }
                self.buf.drain(..esc);
                return events;
            }

            if rest.starts_with(TSP_OPEN_PREFIX) {
                if let Some((payload_end, next_pos)) = find_st_end(&rest[TSP_OPEN_PREFIX.len()..]) {
                    let payload = &rest[TSP_OPEN_PREFIX.len()..TSP_OPEN_PREFIX.len() + payload_end];
                    if let Some(id) = extract_json_id(payload) {
                        self.open_surface = Some(id);
                    }
                    cursor = esc + TSP_OPEN_PREFIX.len() + next_pos;
                    continue;
                }
                self.buf.drain(..esc);
                return events;
            }

            if rest.starts_with(TSP_CLOSE_PREFIX) || rest.starts_with(TSP_EXIT_PREFIX) {
                let pfx_len = TSP_CLOSE_PREFIX.len();
                if let Some((payload_end, next_pos)) = find_st_end(&rest[pfx_len..]) {
                    let payload = &rest[pfx_len..pfx_len + payload_end];
                    let closed = extract_json_id(payload);
                    if closed.is_none() || closed == self.open_surface {
                        self.open_surface = None;
                    }
                    if let Some(cid) = &closed {
                        self.editors.retain(|e| &e.sf != cid);
                        if self
                            .focused_editor
                            .as_ref()
                            .is_some_and(|(sf, _)| sf == cid)
                        {
                            self.focused_editor = None;
                        }
                    } else {
                        self.editors.clear();
                        self.focused_editor = None;
                    }
                    self.editor_dirty = true;
                    cursor = esc + pfx_len + next_pos;
                    continue;
                }
                self.buf.drain(..esc);
                return events;
            }

            if rest.starts_with(TSP_FRAME_PREFIX) {
                if let Some((payload_end, next_pos)) = find_st_end(&rest[TSP_FRAME_PREFIX.len()..])
                {
                    let payload =
                        rest[TSP_FRAME_PREFIX.len()..TSP_FRAME_PREFIX.len() + payload_end].to_vec();
                    self.ingest_tsp_frame(&payload);
                    cursor = esc + TSP_FRAME_PREFIX.len() + next_pos;
                    continue;
                }
                self.buf.drain(..esc);
                return events;
            }

            if is_prefix_of_any(rest) {
                self.buf.drain(..esc);
                return events;
            }

            cursor = esc + 1;
        }

        self.buf.clear();
        events
    }

    fn ingest_tsp_frame(&mut self, raw: &[u8]) {
        if raw.starts_with(b"{") {
            self.parse_tsp_frame_json(raw);
            return;
        }
        // Chunked frame: `c=<id>;[m=1;]<piece>`
        let Some(first_semi) = raw.iter().position(|&b| b == b';') else {
            return;
        };
        let key_part = &raw[..first_semi];
        let Some(cid_bytes) = key_part.strip_prefix(b"c=") else {
            return;
        };
        let Ok(cid) = std::str::from_utf8(cid_bytes) else {
            return;
        };
        let rest = &raw[first_semi + 1..];
        let (more, body) = if let Some(after) = rest.strip_prefix(b"m=1;") {
            (true, after)
        } else if let Some(after) = rest.strip_prefix(b"m=0;") {
            (false, after)
        } else {
            (false, rest)
        };
        if more {
            let entry = self.chunked_frames.entry(cid.to_owned()).or_default();
            if entry.len() + body.len() <= 2 * 1024 * 1024 {
                entry.extend_from_slice(body);
            } else {
                self.chunked_frames.remove(cid);
            }
        } else if let Some(mut assembled) = self.chunked_frames.remove(cid) {
            assembled.extend_from_slice(body);
            self.parse_tsp_frame_json(&assembled);
        } else {
            self.parse_tsp_frame_json(body);
        }
    }

    fn parse_tsp_frame_json(&mut self, payload: &[u8]) {
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(payload) else {
            return;
        };
        let Some(sf) = val.get("sf").and_then(serde_json::Value::as_str) else {
            return;
        };
        let Some(ops) = val.get("ops").and_then(serde_json::Value::as_array) else {
            return;
        };
        for op in ops {
            let Some(arr) = op.as_array() else { continue };
            let Some(kind) = arr.first().and_then(serde_json::Value::as_str) else {
                continue;
            };
            match kind {
                "add" => {
                    if let Some(node) = arr.get(4) {
                        self.scan_node_for_editors(sf, node);
                    }
                }
                "set" => {
                    if let (Some(id), Some(props)) = (
                        arr.get(1).and_then(serde_json::Value::as_str),
                        arr.get(2).and_then(serde_json::Value::as_object),
                    ) {
                        if let Some(sendable) =
                            props.get("sendable").and_then(serde_json::Value::as_bool)
                        {
                            self.upsert_editor(sf, id, Some(sendable), None);
                        }
                        if let Some(text_val) = props.get("text") {
                            let new_units = text_val
                                .as_str()
                                .map(|s| s.encode_utf16().collect::<Vec<u16>>())
                                .unwrap_or_default();
                            if let Some(ed) =
                                self.editors.iter_mut().find(|e| e.sf == sf && e.id == id)
                            {
                                ed.units = new_units;
                                self.editor_dirty = true;
                            }
                        }
                    }
                }
                "text" => {
                    if let (Some(id), Some(mode), Some(s)) = (
                        arr.get(1).and_then(serde_json::Value::as_str),
                        arr.get(2).and_then(serde_json::Value::as_str),
                        arr.get(3).and_then(serde_json::Value::as_str),
                    ) && let Some(ed) =
                        self.editors.iter_mut().find(|e| e.sf == sf && e.id == id)
                    {
                        match mode {
                            "append" => ed.units.extend(s.encode_utf16()),
                            "replace" => ed.units = s.encode_utf16().collect(),
                            _ => {}
                        }
                        self.editor_dirty = true;
                    }
                }
                "splice" => {
                    if let (Some(id), Some(at), Some(del), Some(s)) = (
                        arr.get(1).and_then(serde_json::Value::as_str),
                        arr.get(2).and_then(serde_json::Value::as_u64),
                        arr.get(3).and_then(serde_json::Value::as_u64),
                        arr.get(4).and_then(serde_json::Value::as_str),
                    ) && let Some(ed) =
                        self.editors.iter_mut().find(|e| e.sf == sf && e.id == id)
                    {
                        let start = (at as usize).min(ed.units.len());
                        let end = start.saturating_add(del as usize).min(ed.units.len());
                        ed.units.splice(start..end, s.encode_utf16());
                        self.editor_dirty = true;
                    }
                }
                "focus" => {
                    match arr.get(1).and_then(serde_json::Value::as_str) {
                        Some(id) => {
                            self.focused_editor = Some((sf.to_owned(), id.to_owned()));
                        }
                        None => {
                            if self
                                .focused_editor
                                .as_ref()
                                .is_some_and(|(cur_sf, _)| cur_sf == sf)
                            {
                                self.focused_editor = None;
                            }
                        }
                    }
                    self.editor_dirty = true;
                }
                "rm" | "del" | "remove" => {
                    if let Some(id) = arr.get(1).and_then(serde_json::Value::as_str) {
                        let before = self.editors.len();
                        self.editors.retain(|e| !(e.sf == sf && e.id == id));
                        if self
                            .focused_editor
                            .as_ref()
                            .is_some_and(|(cur_sf, cur_id)| cur_sf == sf && cur_id == id)
                        {
                            self.focused_editor = None;
                            self.editor_dirty = true;
                        } else if self.editors.len() != before {
                            self.editor_dirty = true;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn scan_node_for_editors(&mut self, sf: &str, node: &serde_json::Value) {
        let Some(obj) = node.as_object() else { return };
        let k = obj.get("k").and_then(serde_json::Value::as_str).unwrap_or("");
        if (k == "editor" || k == "input")
            && let Some(id) = obj.get("id").and_then(serde_json::Value::as_str)
        {
            let props = obj.get("p").and_then(serde_json::Value::as_object).unwrap_or(obj);
            let sendable = props.get("sendable").and_then(serde_json::Value::as_bool);
            let units = props
                .get("text")
                .and_then(serde_json::Value::as_str)
                .map(|s| s.encode_utf16().collect());
            self.upsert_editor(sf, id, sendable, units);
        }
        if let Some(children) = obj.get("c").and_then(serde_json::Value::as_array) {
            for child in children {
                self.scan_node_for_editors(sf, child);
            }
        }
    }

    fn upsert_editor(
        &mut self,
        sf: &str,
        id: &str,
        sendable: Option<bool>,
        units: Option<Vec<u16>>,
    ) {
        if let Some(existing) = self.editors.iter_mut().find(|e| e.sf == sf && e.id == id) {
            if let Some(s) = sendable {
                existing.sendable = s;
            }
            if let Some(u) = units {
                existing.units = u;
                self.editor_dirty = true;
            }
            return;
        }
        self.editors.push(TrackedEditor {
            sf: sf.to_owned(),
            id: id.to_owned(),
            sendable: sendable.unwrap_or(false),
            units: units.unwrap_or_default(),
        });
        self.editor_dirty = true;
    }
}

fn is_prefix_of_any(rest: &[u8]) -> bool {
    [
        OSC_PREFIX,
        TSP_OPEN_PREFIX,
        TSP_CLOSE_PREFIX,
        TSP_EXIT_PREFIX,
        TSP_FRAME_PREFIX,
    ]
    .iter()
    .any(|p| rest.len() < p.len() && p.starts_with(rest))
}

fn find_osc_end(s: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i < s.len() {
        if s[i] == 0x07 {
            return Some((i, i + 1));
        }
        if s[i] == 0x1b && i + 1 < s.len() && s[i + 1] == b'\\' {
            return Some((i, i + 2));
        }
        i += 1;
    }
    None
}

fn find_st_end(s: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i + 1 < s.len() {
        if s[i] == 0x1b && s[i + 1] == b'\\' {
            return Some((i, i + 2));
        }
        i += 1;
    }
    None
}

fn extract_json_id(payload: &[u8]) -> Option<String> {
    let val: serde_json::Value = serde_json::from_slice(payload).ok()?;
    val.get("id")?.as_str().map(str::to_owned)
}

fn parse_user_var(payload: &[u8]) -> Option<TapEvent> {
    let text = std::str::from_utf8(payload).ok()?;
    let (key, b64) = text.split_once('=')?;
    let decoded = decode_base64(b64.trim())?;
    let val = String::from_utf8(decoded).ok()?;
    match key {
        "omp_session_file" if !val.trim().is_empty() => Some(TapEvent::SessionId {
            harness: "omp".to_owned(),
            id: val.trim().to_owned(),
        }),
        "tern_acp_session" => {
            let (agent, id) = val.split_once(':')?;
            let agent = agent.trim();
            let id = id.trim();
            if agent.is_empty() || id.is_empty() {
                return None;
            }
            Some(TapEvent::SessionId {
                harness: agent.to_owned(),
                id: id.to_owned(),
            })
        }
        _ => None,
    }
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b'\r' | b'\n' | b' ' => continue,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_builder_supports_tern_and_cli() {
        assert_eq!(
            build_command("claude", Mode::Tern, Some("s1"), None, None, &[]),
            (
                "tern".to_owned(),
                vec![
                    "acp".to_owned(),
                    "--typed=claude".to_owned(),
                    "--resume".to_owned(),
                    "s1".to_owned(),
                ]
            )
        );
        assert_eq!(
            build_command("claude", Mode::Cli, Some("s1"), None, None, &[]),
            (
                "claude".to_owned(),
                vec!["--resume".to_owned(), "s1".to_owned()]
            )
        );
        assert_eq!(
            build_command("codex", Mode::Cli, Some("c1"), None, None, &[]),
            (
                "codex".to_owned(),
                vec!["resume".to_owned(), "c1".to_owned()]
            )
        );
        assert_eq!(
            build_command(
                "omp",
                Mode::Tern,
                Some("/tmp/s.jsonl"),
                None,
                None,
                &["--foo".into()]
            ),
            (
                "omp".to_owned(),
                vec![
                    "--resume".to_owned(),
                    "/tmp/s.jsonl".to_owned(),
                    "--foo".to_owned()
                ]
            )
        );
    }

    #[test]
    fn passive_tap_parses_split_osc_and_tsp_surfaces() {
        let mut tap = PassiveTap::default();
        // base64("claude:abc-123") = "Y2xhdWRlOmFiYy0xMjM="
        // base64("/tmp/omp.jsonl") = "L3RtcC9vbXAuanNvbmw="
        let stream = concat!(
            "hello",
            "\x1b_tsp;o;{\"id\":\"sf1\",\"mode\":\"inline\"}\x1b\\",
            "\x1b]1337;SetUserVar=tern_acp_session=Y2xhdWRlOmFiYy0xMjM=\x07",
            "\x1b]1337;SetUserVar=omp_session_file=L3RtcC9vbXAuanNvbmw=\x1b\\"
        );
        let mut events = Vec::new();
        for chunk in stream.as_bytes().chunks(7) {
            events.extend(tap.feed(chunk));
        }
        assert_eq!(tap.open_surface(), Some("sf1"));
        assert_eq!(
            events,
            vec![
                TapEvent::SessionId {
                    harness: "claude".to_owned(),
                    id: "abc-123".to_owned(),
                },
                TapEvent::SessionId {
                    harness: "omp".to_owned(),
                    id: "/tmp/omp.jsonl".to_owned(),
                },
            ]
        );
        tap.feed(b"\x1b_tsp;c;{\"id\":\"sf1\"}\x1b\\");
        assert_eq!(tap.open_surface(), None);
    }

    #[test]
    fn passive_tap_tracks_sendable_editor_across_add_set_and_chunks() {
        let mut tap = PassiveTap::default();
        let frame = concat!(
            "\x1b_tsp;f;{\"sf\":\"s1\",\"s\":1,\"ops\":[[\"add\",\"root\",\"s1\",null,",
            "{\"id\":\"root\",\"k\":\"col\",\"c\":[",
            "{\"id\":\"other\",\"k\":\"editor\",\"p\":{\"sendable\":false}},",
            "{\"id\":\"composer\",\"k\":\"editor\",\"p\":{\"sendable\":true}}",
            "]}]]}\x1b\\"
        );
        let _ = tap.feed(frame.as_bytes());
        assert_eq!(tap.sendable_editor(), Some(("s1", "composer")));

        let _ = tap.feed(
            b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":2,\"ops\":[[\"set\",\"composer\",{\"sendable\":false}]]}\x1b\\",
        );
        assert_eq!(tap.sendable_editor(), None);

        let _ = tap.feed(b"\x1b_tsp;f;c=k1;m=1;{\"sf\":\"s1\",\"s\":3,\"ops\":[[\"set\",\x1b\\");
        assert_eq!(tap.sendable_editor(), None);
        let _ = tap.feed(b"\x1b_tsp;f;c=k1;\"composer\",{\"sendable\":true}]]}\x1b\\");
        assert_eq!(tap.sendable_editor(), Some(("s1", "composer")));

        let _ = tap.feed(b"\x1b_tsp;x;{\"id\":\"s1\"}\x1b\\");
        assert_eq!(tap.sendable_editor(), None);
    }

    #[test]
    fn passive_tap_tracks_editor_text_via_text_splice_set_and_focus() {
        let mut tap = PassiveTap::default();
        let add = concat!(
            "\x1b_tsp;f;{\"sf\":\"s1\",\"s\":1,\"ops\":[",
            "[\"add\",\"dock\",\"s1\",null,{\"id\":\"dock\",\"k\":\"col\",\"c\":[",
            "{\"id\":\"ed\",\"k\":\"editor\",\"p\":{\"sendable\":true,\"text\":\"\"}}",
            "]}],",
            "[\"focus\",\"ed\"]",
            "]}\x1b\\"
        );
        let _ = tap.feed(add.as_bytes());
        assert_eq!(
            tap.take_editor_sync(),
            Some(EditorSync::Update {
                sf: "s1".to_owned(),
                id: "ed".to_owned(),
                units: Vec::new(),
            })
        );
        assert_eq!(tap.take_editor_sync(), None);

        let _ = tap.feed(
            b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":2,\"ops\":[[\"splice\",\"ed\",0,0,\"/d2 ag\"]]}\x1b\\",
        );
        let _ = tap.feed(
            b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":3,\"ops\":[[\"text\",\"ed\",\"append\",\"y\"]]}\x1b\\",
        );
        assert_eq!(
            tap.take_editor_sync(),
            Some(EditorSync::Update {
                sf: "s1".to_owned(),
                id: "ed".to_owned(),
                units: "/d2 agy".encode_utf16().collect(),
            })
        );

        let _ = tap.feed(
            b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":4,\"ops\":[[\"set\",\"ed\",{\"text\":\"\"}]]}\x1b\\",
        );
        assert_eq!(
            tap.take_editor_sync(),
            Some(EditorSync::Update {
                sf: "s1".to_owned(),
                id: "ed".to_owned(),
                units: Vec::new(),
            })
        );
    }

    #[test]
    fn outbound_sendable_and_focus_do_not_clobber_inbound_edit_buffer() {
        let mut tap = PassiveTap::default();
        let add = concat!(
            "\x1b_tsp;f;{\"sf\":\"s1\",\"s\":1,\"ops\":[",
            "[\"add\",\"ed\",\"s1\",null,{\"id\":\"ed\",\"k\":\"editor\",\"p\":{\"sendable\":false,\"text\":\"\"}}]",
            "]}\x1b\\"
        );
        let _ = tap.feed(add.as_bytes());
        let _ = tap.take_editor_sync();

        // User types `/` via native Tern editor (`ev: "edit"`), mirrored into tap.
        let slash_units: Vec<u16> = "/".encode_utf16().collect();
        tap.note_editor("s1", "ed", &slash_units);

        // App flips `sendable: true` without sending `text` — must NOT emit a stale empty sync.
        let _ = tap.feed(
            b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":2,\"ops\":[[\"set\",\"ed\",{\"sendable\":true}]]}\x1b\\",
        );
        assert_eq!(tap.take_editor_sync(), None);

        // App re-focuses editor — sync must carry the real inbound buffer, never empty.
        let _ = tap.feed(
            b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":3,\"ops\":[[\"focus\",\"ed\"]]}\x1b\\",
        );
        assert_eq!(
            tap.take_editor_sync(),
            Some(EditorSync::Update {
                sf: "s1".to_owned(),
                id: "ed".to_owned(),
                units: slash_units,
            })
        );
    }
}
