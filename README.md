# better_pulsemixer

better_pulsemixer is a volume control surface for PipeWire and PulseAudio
written in Rust — the pulsemixer idea rebuilt as a single compiled binary
with a mouse-friendly TUI and a scriptable CLI.

## Concept

- UX without fighting the interface: a live TUI (ratatui) with mouse support,
  fuzzy search across streams and devices, and presets for common setups.
- PipeWire-native control, not just the PulseAudio compatibility layer:
  inspect and edit links and routes, manage virtual devices (null sinks,
  loopbacks) — things upstream pulsemixer cannot do.
- Scriptable by default: a stable non-interactive CLI with JSON output for
  waybar, scripts, and hotkey daemons.

The feature spec is being written on the `better_pulsemixer` Kanban board;
this repository is the skeleton that work grows into.

## Status

Skeleton: repository, Rust scaffold, CI. Design spec: pending (board
`better_pulsemixer`).

## Conventions

- One issue / one branch / one worktree per independently reviewable task.
- Secrets never enter the repository; runtime credentials live in the
  environment only.
- `nix develop` provides the toolchain; `make check` (fmt, clippy, tests)
  must stay green before every push.
