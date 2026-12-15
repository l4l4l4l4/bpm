# bpm

`bpm` is a keyboard-only Linux terminal audio mixer and scriptable JSON CLI for PipeWire.
It talks to PipeWire natively via `libpipewire` and falls back to PulseAudio (`pactl`) when native PipeWire is unavailable.

## Building and running

With Nix (`npins`):

```sh
nix-build
./result/bin/bpm
```

With Cargo (`pkg-config`, `clang`, and `pipewire` development headers required):

```sh
cargo build --release
./target/release/bpm --help
```

## CLI

Running `bpm` with no subcommand starts the interactive TUI.
Passing a command runs one-shot control suitable for keybindings and scripts.

```text
bpm [GLOBAL FLAGS] [COMMAND [ARGS]]
```

Global flags:

- `--json` — emit structured JSON (`schema_version = 1`), including structured error envelopes.
- `--backend auto|native|pulse` — force backend selection (default: `auto`).
- `--target sink|source|stream` — restrict selector matching to one object kind.

Commands:

- `list [SELECTOR]` — list matching sinks, sources, and streams.
- `get SELECTOR` — inspect a single object.
- `set SELECTOR volume VALUE [--channel NAME|INDEX]` — set volume (`0..150%`, linear `0..3.375`, or `<n>dB` / `-infdB`).
- `inc SELECTOR [--by VALUE] [--channel NAME|INDEX]` — increase volume (default `5%`).
- `dec SELECTOR [--by VALUE] [--channel NAME|INDEX]` — decrease volume (default `5%`).
- `mute SELECTOR [--off|--toggle]` — mute, unmute, or toggle mute.
- `toggle SELECTOR` — toggle mute.
- `default [SELECTOR]` — print or set the default sink/source.
- `move STREAM_SELECTOR DEVICE_SELECTOR` — move a stream to another device.

Selectors accept `[sink:|source:|stream:]@default`, `id:ID`, `name:GLOB`, `app:GLOB`, or a literal match.
Ambiguous selectors fail with a non-zero exit code and list candidate matches instead of guessing.

## TUI keybindings

| Key | Action |
| --- | --- |
| `j` / `k` or `↑` / `↓` | Move selection |
| `h` / `l` or `←` / `→` | Adjust volume |
| `H` / `L` or `Shift+←` / `Shift+→` | Adjust volume by 10% |
| `1`–`9`, `0` | Jump to 10%–100% |
| `m` | Mute / unmute |
| `Space` | Lock / unlock per-channel control |
| `Enter` | Context menu |
| `F1` / `F2` / `Tab` | Switch views |

The Nix package installs `themes/gruvbox.default.theme`; if no theme file is present, `bpm` falls back to terminal ANSI colors.
