# Lan Mouse — headless auto-start setup (macOS) + two-machine overview

Notes for running lan-mouse **completely headless** on a Mac as a replacement
for Deskflow, sharing mouse/keyboard **bidirectionally** with a Linux desktop
(GNOME / Wayland). Both machines both capture and emulate, so the cursor crosses
the shared edge in either direction and returns the same way it left — no
release-bind chord needed for normal use (the chord in the config is still there
as an escape hatch).

In this example the Linux desktop (`linux-desktop`, GNOME 46 / Wayland) sits to
the **left** of the Mac (`my-mac`, Apple Silicon, macOS 15) — mirror the
positions to match your own layout.

```
  linux-desktop (Linux/GNOME)       |      my-mac (macOS)
        cross into the desktop  <---------  [ left edge of the Mac ]
        cross back to the Mac   --------->  [ right edge of the desktop ]
```

Substitute your own hostnames throughout. Nothing here except the source
patches (§7) lives in the repo — the rest are machine-level changes recorded
for reproducibility. The Linux side is documented in
[`desktop-setup.md`](desktop-setup.md).

## 1. Headless release build

This fork has no GTK and no default features; the macOS capture **and** emulation
backends compile unconditionally for the `macos` target, so a plain release build
yields a working headless daemon that can both send to and receive from the
desktop:

```sh
rustup default stable            # if Rust isn't installed: https://rustup.rs
cargo build --release
```

The `daemon` subcommand runs as a pure background service (no menu-bar icon, no
Dock icon). Auto-probe selects `MacOS` for capture and `macos` for emulation.

## 2. Install

```sh
mkdir -p ~/.local/bin
cp -f target/release/lan-mouse ~/.local/bin/lan-mouse
```

> Rebuilding changes the binary's code-signature hash, which invalidates the
> macOS TCC grants in §4 — you have to re-add them after **every** rebuild.
> Prefer putting receiver-side tweaks on the Linux box (see §7) to avoid
> re-granting. See §4 for the restart-after-grant gotcha.

## 3. Config

`~/.config/lan-mouse/config.toml` — the desktop is a client to the **left**,
armed on startup (required for headless — there's no GUI to click "activate").
Because this is bidirectional, `[authorized_fingerprints]` is **required**: the
desktop connects back to the Mac when you cross from the desktop into the Mac,
and the Mac (as listener) only accepts an authorized fingerprint.

```toml
port = 4242
release_bind = [ "KeyLeftCtrl", "KeyLeftShift", "KeyLeftMeta", "KeyLeftAlt" ]

[[clients]]
hostname = "linux-desktop.local"   # mDNS name of the desktop
# ips = [ "192.168.x.x" ]          # optional static LAN address(es) if mDNS is flaky
position = "left"
activate_on_startup = true

[authorized_fingerprints]
# the desktop's TLS fingerprint, so it may push the cursor back to the Mac
"00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff:00:11" = "linux-desktop"
```

No `capture_backend` / `emulation_backend` overrides are needed — auto-probe
picks `MacOS` + `macos` on this platform.

The TLS cert is generated on first run at `~/.config/lan-mouse/lan-mouse.pem`.
Get this Mac's fingerprint (to authorize on the desktop) with:

```sh
openssl x509 -in ~/.config/lan-mouse/lan-mouse.pem -outform DER \
  | shasum -a 256 | awk '{print $1}' | sed 's/../&:/g; s/:$//'
```

## 4. macOS permissions (manual — the headless build never prompts)

The headless build only *preflight-checks* TCC (it never calls the requesting
APIs, since the GUI normally owns that prompt), so the grants must be added by
hand. In **System Settings → Privacy & Security**, add
`/Users/<you>/.local/bin/lan-mouse` to **both**:

- **Accessibility** (needed by capture *and* emulation)
- **Input Monitoring** (needed by capture)

Use the `+` button, then ⌘⇧G to type the path (or ⌘⇧. to reveal the hidden
`.local` folder).

> **Restart the daemon after granting.** A daemon that was already running when
> you granted the permission has cached the *denial* from its startup probe:
> capture self-heals within ~2 s (it retries `InputCapture::new` on a loop), but
> emulation selects its backend only once at startup, so it stays on `dummy`
> until a restart re-probes it onto `macos`. Kick it once:

```sh
launchctl kickstart -k gui/$(id -u)/de.feschber.LanMouse
```

A healthy log (`~/Library/Logs/lan-mouse.log`) shows `using capture backend:
MacOS` **and** `using emulation backend: macos`, and **no** "accessibility
permission is required" warnings.

## 5. Auto-start (LaunchAgent)

`~/Library/LaunchAgents/de.feschber.LanMouse.plist` runs `lan-mouse daemon` at
login (`RunAtLoad` + `KeepAlive`, `ProcessType=Interactive` so it runs in the
GUI session), logging to `~/Library/Logs/lan-mouse.log`. Load it with:

```sh
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/de.feschber.LanMouse.plist
```

## 6. Fingerprint exchange (mutual authorization)

lan-mouse is peer-to-peer and DTLS-encrypted; each side must authorize the
other's cert fingerprint (this matters in **both** directions now):

- The Mac authorizes the desktop's fingerprint (in the config above, or
  `lan-mouse cli authorize-key "linux-desktop" <fp>` while the daemon runs).
- The desktop authorizes this Mac's fingerprint
  (`lan-mouse cli authorize-key "my-mac" <mac-fp>` on the desktop).

Without both, the connecting side gets `Alert is Fatal or Close Notify`.

## 7. Resilience — self-healing & network drops (laptop-friendly)

This is the behaviour to expect when the Mac disconnects from the LAN, sleeps,
or moves between networks. **You never get stranded, and you never need to
restart the daemon for a network event** — a restart is only needed after a
*rebuild* (the TCC re-grant in §4).

Three independent self-heal mechanisms:

1. **Capture backend self-heal** (`src/capture.rs`, 2 s retry) — if the macOS
   event tap fails to start or the OS tears it down (permission not yet granted,
   or the tap disabled after resume / heavy load), the capture task recreates it
   within ~2 s.
2. **Emulation backend self-heal** (`src/emulation.rs`, 2 s retry) — recreates
   the backend if it errors. On the Mac the `macos` backend never goes stale, so
   this is effectively a no-op here (it matters on the desktop, see
   [`desktop-setup.md`](desktop-setup.md)).
3. **Network reconnect** (`src/connect.rs`) — the outbound link to the desktop
   is **lazy / on-demand**: it's established when you cross the edge,
   health-checked by a ping/pong (≈2 s to notice a dead peer), and torn down on
   any receive error. When the network returns, the **next edge crossing**
   re-establishes it automatically (5 s connect timeout, all resolved IPs tried
   in parallel).

What that means in practice:

- **Cursor on the Mac when the network drops:** the idle connection closes within
  ~2 s. If you try to cross while still offline, the connect times out and the
  capture is released — the cursor just stays on the Mac. No harm.
- **Cursor driving the desktop when the network drops:** your next mouse move or
  keypress hits a failed send, which immediately releases capture — the cursor
  **snaps back to the Mac** on its own. (The desktop's 1 s watchdog also releases
  any keys it was holding, so no stuck modifiers there.)
- **Sleep / lid close → resume:** the daemon resumes, the dead connection is
  cleaned up, the capture tap re-creates itself within ~2 s if macOS disabled it,
  and the link reconnects on your next crossing.
- **Back on the LAN:** works again on the next crossing. Desktop→Mac crossing
  needs to reach the Mac's *current* IP, which is why the desktop config keeps
  both the `.local` mDNS name and (optionally) a static IP — if the Mac's LAN IP
  changes, mDNS covers it.

## 8. Source changes in this fork

Three repo changes make the two-machine setup usable. All are committed; the
first is cross-platform, the other two only compile on Linux (`libei`).

### a. Emulation self-heal — `src/emulation.rs`

On GNOME the desktop's libei/EIS emulation stream is torn down by the compositor
after the session sits idle. Stock lan-mouse logs
`input emulation exited: event stream closed`, disables emulation, and then
**waits forever for a manual `enable-emulation`** — so the first Mac→desktop
cross after an idle period silently did nothing until a service restart.

`EmulationTask::run()` now auto-retries after a short (2 s) timeout instead of
blocking on a re-enable request, so emulation self-heals. During active use the
stream stays warm; after a long idle the first cross may bounce once and then
work within ~2 s. The macOS native backend never goes stale, so this is a no-op
there. (`src/capture.rs` has the mirror-image self-heal for the capture side —
see §7.)

### b. Ctrl ↔ Super swap — `input-emulation/src/libei.rs`

Mirrors the old Deskflow `ctrl = super` per-screen remap: on the Linux receiver,
emulated `Ctrl` and `Super/Meta` key codes are swapped (via `remap::swap_ctrl_super`,
gated by `const SWAP_CTRL_SUPER`). So ⌘ on the Mac acts as Ctrl on the desktop
and Ctrl acts as Super. Only the discrete `Key` events need remapping — the
libei backend ignores `KeyboardEvent::Modifiers`.

### c. Invert scroll direction — `input-emulation/src/libei.rs`

macOS "natural" scrolling sends the opposite sign to what libei/Linux expects,
so the wheel felt reversed on the desktop. Emulated `Axis` / `AxisDiscrete120`
values are negated (via `remap::invert_scroll`, `const INVERT_SCROLL`).

> Both (b) and (c) are receiver-side, defined as pure, unit-tested consts in
> `input-emulation/src/remap.rs`, so they only affect what the Linux desktop
> emulates from remote input — the Mac's own input is untouched.

### d. Scroll wheel — one detent = one notch (`input-capture/src/macos.rs`)

libei/mutter quantize discrete scroll in units of 120 (= one wheel notch), so
the old scaling of `120/3` per detent rounded sub-notch values down and dropped
roughly two of every three wheel clicks. Each physical detent now emits a full
120 (`LINES_PER_STEP = 1`), so no clicks are lost on the desktop.

### e. Enter at the crossing point (proto `Enter` + receiver warp)

Crossing the shared edge used to resume the cursor wherever it last sat on the
other screen. The `Enter` event now carries the normalized position along the
crossed edge (`ProtoEvent::Enter(Position, f32)`); the receiver places the
cursor at that point. On macOS this is a `CGWarpMouseCursorPosition`; on the
libei desktop it uses a corner-pin (needs `screen_width`/`screen_height` in the
desktop config — see [`desktop-setup.md`](desktop-setup.md) §4). The Mac queries
its own display, so it needs no config.

## 9. Menu-bar indicator + text transfer

A native `NSStatusItem` menu-bar agent (the macOS parity of the Linux tray
indicator) lets you Start / Stop / Restart the daemon, view logs, and move text
between the machines. Build and install it with:

```sh
./mac-indicator/build.sh
```

That compiles a small LSUIElement `.app` into `~/Applications`, registers a
login LaunchAgent (`de.feschber.LanMouseIndicator`), and drops an icon in the
menu bar (green = running, red = stopped). Full details in
[`mac-indicator/README.md`](mac-indicator/README.md).

### Text transfer (replaces the old auto-sync clipboard)

The old cross-the-edge clipboard sync is **gone** — it rode the GNOME 46
clipboard portal, which crashed `xdg-desktop-portal-gnome` and locked up input on
**both** machines (see [`desktop-setup.md`](desktop-setup.md) §10). In its place
is an **explicit, portal-free** transfer driven from the tray icons:

- **Send clipboard → peer** reads the local clipboard (`pbpaste`, no portal) and
  pushes it to the other machine over the existing encrypted link.
- On the receiving machine the daemon writes the text to an inbox file
  (`~/Library/Caches/lan-mouse-inbox`) and the indicator **auto-copies it onto
  the local clipboard** (`pbcopy`) within ~3 s, with a notification — so you just
  Send on one machine and paste (⌘V) on the other.
- **Paste received text** is a manual fallback that re-copies the last received
  text onto the clipboard.

The daemon itself never touches the OS clipboard (the indicator does the
`pbpaste`/`pbcopy`), so there is no portal to crash. No config toggle is
involved — the buttons are always available.

## Cutover from Deskflow

If migrating from Deskflow, disable its server LaunchAgent
(`~/Library/LaunchAgents/org.deskflow.server.plist` → `.disabled`) and quit the
running app so the two don't both grab the shared edge:

```sh
osascript -e 'quit app "Deskflow"'   # or: pkill -x Deskflow; pkill -f deskflow-core
```
