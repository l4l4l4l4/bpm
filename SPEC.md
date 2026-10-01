# bpm — Specification

**bpm** (*better pulsemixer*) is a keyboard-only Linux terminal audio mixer and scriptable JSON CLI for PipeWire (native) with an explicit PulseAudio (`pactl`) fallback.

---

## 1. Repository & Architecture Constraints

The final repository must be strictly minimalist:

```text
.gitignore
Cargo.toml
Cargo.lock
flake.nix
flake.lock
README.md      # 4–8 lines max (what it is, `nix run .`, `--help`)
src/main.rs    # entire application in ONE Rust file
themes/ with gruvbox.default.theme being gruvbox (like in my nvim)
```



### Code Quality Rules (No Code Smells)
- **Single binary & crate name:** `bpm` (version `0.1.0`, Rust edition `2024`). No `better-pulsemixer` aliases or references.
- **No hardcoded themes:** Do **not** embed color palettes, hex codes, TOML themes, `--theme`, `theme list`, or theme pickers. Use standard terminal ANSI colors so `bpm` natively inherits the user's terminal theme.
- **Single source of truth:** Volume math (`MAX_VOLUME_PERCENT`, `MAX_VOLUME_LINEAR`, `linear_to_percent`, `percent_to_linear`, `linear_to_db`, `Volume::from_linear`, `Volume::channel_gains`), stream direction helpers (`is_capture_stream`, `stream_target_kind`), and name validators must exist once and be shared by CLI, TUI, presets, and backends.
- **Typed everything:** Parse CLI arguments directly into a typed `Command` enum (no multi-pass string matching on raw `Vec<String>`). Use typed `#[derive(Serialize)]` structs for all JSON outputs and preset reports (no mutating untyped `serde_json::Value` maps).
- **Zero production panics:** No `.unwrap()`, `.expect()`, panicking indexing, or `_ => unreachable!()` traps in non-test code.
- **Minimal dependencies:** Only what is actually used (`anyhow`, `crossterm`, `glob`, `pipewire`, `ratatui`, `serde`, `serde_json`, `toml`, `unicode-segmentation`). Do not add `unicode-width` or other single-line deps.
- **Nix flake (`flake.nix`):** Exports `packages.default`, `packages.bpm`, `apps.default`, `checks.package`, `devShells.default`, and `formatter` (`nixfmt`) for `x86_64-linux` and `aarch64-linux`. Wraps `$out/bin/bpm` with `pkgs.pulseaudio` (`pactl`) on `PATH` for Pulse fallback. Uses `lib.fileset` (`./Cargo.toml`, `./Cargo.lock`, `./src`).

