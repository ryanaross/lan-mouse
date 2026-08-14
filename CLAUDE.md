# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this repo is

A **fork** of [feschber/lan-mouse](https://github.com/feschber/lan-mouse) (Rust software KVM: share one mouse/keyboard across machines over the LAN, DTLS-encrypted).

The fork is **headless and two-machine specific**: a macOS laptop and a GNOME/Wayland Linux desktop, each both capturing and emulating so the cursor crosses the shared screen edge in either direction. Relative to upstream:

- **No GTK frontend.** `main.rs` with no subcommand (or `daemon`) runs the service; control is via `lan-mouse cli …` and the tray indicators in `mac-indicator/` and `linux-indicator/`.
- **Only three backends survive**: `macos`, `libei` (GNOME portals), `dummy`. No X11, no Windows, no layer-shell/wlroots.
- **No human-facing docs.** The upstream `README.md` / `DOC.md` were deleted (they described GTK, X11, Windows and were stale here); `AGENTS.md` just points at this file. The remaining docs are operational: **`macos-setup.md`** (Mac side + fork source changes, §8), **`desktop-setup.md`** (Linux side + portal/GNOME caveats), and `mac-indicator/README.md`. Read the two setup docs before touching capture, emulation, clipboard, or handoff behaviour.

## Commands

```sh
cargo build --release                                    # Mac build (default features = macOS capture+emulation)
cargo build --release --features libei_capture,libei_emulation   # Linux receiver build
cargo test --workspace --all-features                    # all tests
cargo test --workspace --all-features handoff            # one module/test by name substring
cargo fmt --all
cargo clippy --workspace --all-targets --all-features -- -D warnings   # CI denies warnings
LAN_MOUSE_LOG_LEVEL=debug cargo run                      # note: NOT RUST_LOG
```

`.githooks/pre-commit` runs fmt + clippy + tests and fails the commit if fmt changed anything (enable with `git config core.hooksPath .githooks`). CI (`.github/workflows/rust.yml`) runs the same on Linux/macOS/Windows — Windows/X11 build breakage from fork changes is expected noise, not necessarily something to chase.

Runtime smoke tests that need a real OS backend:

```sh
lan-mouse test-capture      # drives the capture backend, prints events
lan-mouse test-emulation    # drives the emulation backend
```

### Deploying

`./deploy.sh [mac|desktop|both]` builds, installs, code-signs (Mac) and restarts both services. Details that matter:

- The Mac binary must be signed with the stable `LanMouse Dev` identity + `de.feschber.LanMouse` identifier (`./setup-signing.sh` once), otherwise every rebuild invalidates the macOS TCC grants for Accessibility / Input Monitoring and the daemon comes up deaf.
- The script refuses to restart the desktop if the Mac's backends didn't come up — a dead Mac is a black hole that strands the cursor and freezes the sending machine.
- Desktop deploys rsync the source to the `home` ssh alias and build there.

## Architecture

Pipeline: `input-capture` → service → DTLS over the wire → service → `input-emulation`.

Workspace crates:

- **`input-event`** — abstract event types and scancode enums. Extend translations here, never per-backend.
- **`input-capture`** — `InputCapture` implements `Stream<CaptureEvent>` and pumps the backend itself; don't short-circuit that loop. Backends: `macos.rs` (CGEventTap), `libei.rs` (GNOME InputCapture portal), `dummy.rs`.
- **`input-emulation`** — `Emulation` trait (`consume`/`create`/`destroy`/`terminate`); tracks `pressed_keys` and releases them on disconnect so a dropped peer can't leave stuck modifiers. `remap.rs` holds the Ctrl↔Super swap.
- **`lan-mouse-proto`** — wire format. Bump the version when serialization changes.
- **`lan-mouse-ipc`** — daemon↔CLI/tray socket, plus the text-transfer inbox path.
- **`lan-mouse-cli`** — the `cli` subcommand.

Root crate (`src/`):

- **`service.rs`** — the hub: owns capture, emulation, client manager, DNS resolver, listener, IPC frontend, and the capture/emulation `Status`.
- **`capture.rs` / `emulation.rs`** — proxies that own the backend, auto-probe it, and self-heal by recreating it after a failure.
- **`connect.rs` / `listen.rs` / `crypto.rs`** — outgoing DTLS connection, incoming DTLS listener, cert generation + sha256 fingerprint auth. Peers authorize each other by fingerprint (`[authorized_fingerprints]`); bidirectional use requires both sides to have the other's.
- **`client.rs`** — per-client handles and the active/inactive state that prevents feedback loops (a machine either sends or receives, never both at once).
- **`cursor_track.rs`** *(fork)* — receiver-side dead-reckoning of the emulated cursor from the known entry point, so a machine with **no** capture session can still push the pointer back out the edge it came in through.
- **`screen_layout.rs`** *(fork)* — where this device's screen edges are. Reads the monitor layout from `org.gnome.Mutter.DisplayConfig` (session bus, same rationale as `idle_inhibit.rs`) and re-reads it on `MonitorsChanged` — a monitor asleep at startup is simply missing from the answer, so a one-shot read strands the daemon with a stale layout. `screen_width`/`screen_height` are only an override now. The unit is the **virtual desktop**, not a monitor — a layout one monitor short puts the release edge in the middle of the screen and bounces the cursor back mid-desktop.
- **`idle_inhibit.rs`** *(fork)* — holds an `org.freedesktop.ScreenSaver` inhibitor on the **session bus** (deliberately not the Inhibit portal) while emulation is up. Without it GNOME idles → locks → tears down the libei stream and refuses to recreate it, and input streams into a no-op until a manual restart.
- **`text_transfer.rs`** *(fork)* — clipboard replacement. The daemon never touches the OS clipboard; received text goes to an inbox file that the tray reads on demand (`pbcopy`/`wl-copy`), and `lan-mouse cli send-text` pushes stdin the other way. The old auto-sync clipboard crashed the GNOME portal and wedged input — don't reintroduce it.

## Invariants worth knowing before changing things

- **Never let a backend silently become `dummy`.** `dummy` is excluded from auto-probe on purpose; a fallback to it turns the machine into a black hole that strands the cursor.
- **Every crossing needs a return path.** A change that only tests entering the receiver is half a feature; `src/handoff_test.rs` exercises the real receiver (DTLS, auth, listen task, emulation proxy) over loopback with a scripted peer and asserts on the return trip. Add to it rather than inventing a new harness.
- **GNOME's InputCapture grant cannot be persisted** — each capture start pops a dialog, and retrying after a denial has wedged the shell. Hence `capture_on_startup = false` on the desktop; capture is armed for a session with `lan-mouse cli enable-capture`.
- **macOS rebuilds invalidate TCC** unless signed with the stable identity (see Deploying). Prefer putting receiver-side experiments on the Linux box.

## Config

`~/.config/lan-mouse/config.toml`; `config.toml` at the repo root is the upstream example. Fork-specific keys are documented in `src/config.rs` (`ConfigToml`): `capture_on_startup`, `screen_width`/`screen_height` (libei receiver only, and now just an override for `screen_layout.rs` — normally unset), plus per-client `enter_hook`. CLI edits (`add-client`, `authorize-key`, …) are in-memory until `lan-mouse cli save-config`.

## Conventions

- `thiserror` for error enums, `Result`/`Option` idioms, `log` for diagnostics.
- Gate OS-specific code at **module** level with `cfg`, not per-function.
- Async: single-threaded Tokio runtime inside a `LocalSet`; model new flows as streams or async methods and avoid blocking.
- rustfmt: `style_edition = "2024"`, `max_width = 100`.
- When you change fork behaviour, update `macos-setup.md` / `desktop-setup.md` (both carry a "source changes in this fork" section) rather than adding new prose docs.
