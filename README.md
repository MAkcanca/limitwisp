<p align="center"><img src="assets/icon.png" width="72" alt=""></p>

<h1 align="center">LimitWisp</h1>

<p align="center">A small, translucent overlay in the corner of your screen that shows how much of your<br>
AI coding plan limits you've used: Claude Code, Codex and Cursor.</p>

<p align="center"><img src="docs/fade.gif" width="500" alt="The overlay fading from dim to clear on click"></p>

It stays dimmed and out of the way. Click it and it becomes readable; move the mouse away and it fades back.
No dashboard, no tray menu to open, nothing to configure: it reads the logins the official tools already
saved on your machine.

![LimitWisp in the corner of a desktop](docs/screenshot-idle.png)

<sub>Screenshots use the built-in sample data (`--demo`).</sub>

## Features

- **Session, weekly and per-model limits** as small bars with the time left until each resets.
  Bars turn amber at 70% and red at 90%.
- **Dimmed at rest** (40% opacity), clear when clicked, fades back when the pointer leaves.
- **Always on top, never in the way**: no taskbar or Alt+Tab entry, and clicking it never takes focus
  from what you're typing in.
- **Drag it anywhere**; the position is remembered, and the nearest corner stays put as rows come and go.
- **Hover** a provider for its plan, the last update time and any error. **Right-click** for Refresh,
  Start with Windows / at login, Reset position and Exit.
- If a refresh fails, the last good numbers stay on screen, faded, with the reason in the tooltip.

## Install

**Windows 10/11** — download `LimitWisp.exe` from [Releases](../../releases) and run it. It's a single
~2 MB file with no runtime to install. Right-click the overlay → *Start with Windows* to keep it around.

**Linux** — download `limitwisp-linux-x86_64` from [Releases](../../releases), `chmod +x` it and run.
Works on X11 and on GNOME/KDE Wayland sessions (through XWayland). Translucency needs a compositing
desktop, which all the common ones are. Needs OpenSSL 3 (`libssl3`), present on current distributions.

**macOS** — not yet: the shared core builds for macOS, but the window layer isn't written.

**From source** — with [Rust](https://rustup.rs) 1.89+: `cargo build --release`
(Linux also needs `libssl-dev` and `pkg-config`).

## Providers

Providers you aren't signed in to are hidden. Sign in once with the official tool and LimitWisp picks it up
on its next refresh. Claude's limits are per account, so the Claude row counts Claude Code, Claude Desktop and
claude.ai use alike, whichever app's login it reads.

| Provider | Login read from | Shows |
|---|---|---|
| Claude Code / Claude Desktop | `~/.claude/.credentials.json` (or `$CLAUDE_CONFIG_DIR`); the Keychain on macOS; Claude Desktop's login (Windows) when there's none or it has expired | 5-hour session, weekly, per-model weekly |
| Codex | `~/.codex/auth.json` (or `$CODEX_HOME`) | whichever windows your plan has (5-hour, weekly) |
| Cursor | Cursor's `state.vscdb` | monthly plan usage |

## Privacy

- Your logins are sent **only to the provider they belong to**: `api.anthropic.com` / `platform.claude.com`
  (Claude), `chatgpt.com` / `auth.openai.com` (Codex), `api2.cursor.sh` (Cursor). Nothing else goes over the
  network: no telemetry, no update checks.
- An expired Claude or Codex token is refreshed and written back to the same file, exactly as the CLI would
  do, so the CLI keeps working. This only happens once the token has actually expired (the CLIs refresh
  their own tokens while you use them), and never if the file changed in the meantime. Cursor's and Claude
  Desktop's logins are only read, never written.
- TLS uses your operating system's own stack and certificate store.
- The usage endpoints are the ones the official tools use. They're not a public API and may change.

## Settings

`settings.json` in `%APPDATA%\LimitWisp` (Windows) or `~/.config/limitwisp` (Linux):

| Key | Default | |
|---|---|---|
| `IdleOpacity` | `0.4` | opacity at rest |
| `ActiveOpacity` | `0.95` | opacity after a click |
| `RefreshMinutes` | `5` | how often to refresh (the endpoints rate-limit, so don't go much lower) |
| `AnchorX`, `AnchorY` | | saved position; delete them (or right-click → Reset position) to return to the corner |

Command-line flags: `--demo` shows sample data, `--anchor X,Y` places the pinned corner at a screen
position, `--idle-opacity N` overrides the idle opacity for one run.

## Resource use

Measured with the demo data after 20 seconds idle:

| | Windows | Linux |
|---|---|---|
| Binary | 1.8 MB | 2.2 MB |
| Private memory | 5 MB | 2 MB |
| Resident memory | 14 MB | 7 MB |
| CPU while idle | 0 | 0 |

There's no busy loop and no redraw timer: the overlay repaints only when a number changes, a countdown
ticks over (at most once a minute) or it's fading. Refreshes run on a short-lived background thread
(three small HTTPS requests every five minutes). Nothing uses the GPU.

## How it works

The overlay is drawn in software ([tiny-skia](https://github.com/linebender/tiny-skia) for shapes;
[skrifa](https://github.com/googlefonts/fontations) and [swash](https://github.com/dfrg/swash) for hinted
text in the system UI font) into a bitmap. A small per-OS layer then shows that bitmap: a layered window on
Windows, an ARGB override-redirect window on X11. Everything else (providers, HTTP, layout) is shared.

```
src/
  app.rs            state, background refresh, what to show
  providers/        claude, codex, cursor (+ demo), system-SQLite reader
  render.rs, text.rs  drawing and text
  platform/         windows.rs, linux.rs (macOS: not yet)
```

## Credits

Inspired by [OpenUsage](https://github.com/robinebers/openusage) for macOS, whose work on the providers'
usage endpoints made this much easier.

## License

[MIT](LICENSE).

LimitWisp is an independent project, not affiliated with Anthropic, OpenAI or Anysphere. Claude, Codex and
Cursor are trademarks of their respective owners.
