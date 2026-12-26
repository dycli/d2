# d2

**Harness-agnostic agent profiles, native Tern launchpad, cross-harness handoff, and scheduled prompts.**

`d2` wraps coding-agent CLIs (`omp`, `claude`, `codex`, `agy`, `vibe`) behind persistent named profiles (`~/.local/state/d2/sessions/<profile>.json`). Switch harnesses or models on the fly, roll over bloated transcripts cleanly, inject prompts into live tabs or headless sessions, and schedule recurring profile runs via `systemd --user` timers.

## Features

- **Persistent profiles:** remember harness, model, working directory, `acta` memory, and per-harness resume IDs.
- **Native Tern launchpad & CLI picker:** opening bare `d2` when `main` is already live launches an `omp`-style composer + tabbed picker (`Harness`, `Model`, `Memory`, `Folder`) with quick-jump pills for existing profiles.
- **Live slash commands (`/d2 ...`):**
  - `/d2 <harness>` — hot-swap harness (`omp`, `claude`, `codex`, `agy`, `vibe`) with automatic context handoff.
  - `/d2 <profile>` — jump to another profile in place.
  - `/d2 mem <name>` — switch `ACTA_MEMORY` for the profile.
  - `/d2 roll` — clean-slate transcript rollover seeded with `stoa` state + recent turns.
  - `/d2 reload` — `exec` into a fresh `d2` binary in place without closing the tab.
- **Prompt delivery & crons:** `d2 send <profile> <prompt>` delivers to live tabs over Unix socket or runs a headless resumed turn; `d2 cron add/ls/run/rm` manages `systemd --user` timers targeting profiles instead of individual harness sessions.

## Build

```sh
cargo build --release
```

## License

Apache License 2.0.
