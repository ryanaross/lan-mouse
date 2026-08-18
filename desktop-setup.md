# Lan Mouse — headless auto-start setup (Linux desktop)

Notes for running lan-mouse on a Linux desktop (`linux-desktop`) as a
**bidirectional** peer with a Mac (`my-mac`): the desktop both emulates input it
receives from the Mac and captures its own edge to drive the Mac back. See
[`macos-setup.md`](macos-setup.md) for the Mac side and the overall layout.
Substitute your own hostnames.

Environment: Ubuntu, GNOME Shell 46, Wayland (mutter). Rust toolchain 1.96.
In this example the Mac sits to the **right** of the desktop.

Nothing here except the source patches (§7) lives in the repo — these are
machine-level changes recorded for reproducibility.

## 1. Permanent inotify limit

The config file-watcher can exhaust the per-user inotify **instance** limit
(`OS file watch limit reached`). Raise it permanently:

`/etc/sysctl.d/99-lan-mouse-inotify.conf`
```
fs.inotify.max_user_instances = 512
fs.inotify.max_user_watches = 131072
```
Apply: `sudo sysctl --system`

## 2. Headless release build (libei capture + emulation)

```sh
cargo build --release --features libei_capture,libei_emulation
```
This fork is headless and bidirectional: the desktop **emulates** input from the
Mac (via libei / the GNOME RemoteDesktop portal) **and captures** its own shared
edge (via the GNOME InputCapture portal) to send back to the Mac. Those two
`libei_*` features are all it needs. GTK, X11/xtst, wlroots and the Windows
backends are gone. The `daemon` subcommand runs purely as a background service.

## 3. Global install

```sh
sudo install -m755 target/release/lan-mouse /usr/local/bin/lan-mouse
```

## 4. Config (bidirectional peer)

`~/.config/lan-mouse/config.toml` — the desktop defines the Mac as a client to
the **right** (so it captures its right edge and sends to the Mac) **and**
authorizes the Mac's fingerprint (so it accepts the Mac's incoming connection
when you cross the other way). Auto-probe selects `input-capture-portal` for
capture and `libei` for emulation, so no backend overrides are needed:

```toml
port = 4242
release_bind = [ "KeyLeftCtrl", "KeyLeftShift", "KeyLeftMeta", "KeyLeftAlt" ]
# this desktop's screen geometry — lets the cursor enter at the crossing point
# instead of resuming its last position (libei can only position via a relative
# "corner-pin", which needs the size), and tells the return path where the edges
# are. Normally you want NEITHER of these set: the layout is read from
# gnome-shell (org.gnome.Mutter.DisplayConfig) and followed as monitors are
# plugged, woken or rearranged, which is the only way to get a multi-monitor
# desktop right.
#
# Set them only to override a compositor that won't answer. They then describe
# the WHOLE VIRTUAL DESKTOP, not one monitor — two 1920x1080 monitors side by
# side are 3840x1080. Getting this wrong is not subtle: with half the real
# width, the cursor enters at the seam between the monitors and the return path
# throws it back to the Mac from the middle of the desktop.
# screen_width = 3840
# screen_height = 1080
# Don't request the InputCapture portal at startup (default: true). GNOME pops
# an "allow remote control" dialog every time capture starts and it can't be
# persisted, so on a mostly-receiving desktop leave capture off at boot and turn
# it on for the session when you actually want to cross back to the Mac:
#   lan-mouse cli enable-capture
capture_on_startup = false
# Exit the daemon after 10 min with nothing driving this desktop (default: never
# exit). While a peer is connected lan-mouse holds a screensaver inhibitor, and it
# keeps a libei stream attached the whole time, so the desktop can't blank or lock
# — see §7. Something has to start it again before the next Mac→desktop crossing;
# today that's manual (`systemctl --user start lan-mouse`) or the tray. Set to 0 /
# omit to disable.
idle_exit_secs = 600
# ...and after 30 min with no peer *connected* at all — the lid-shut / left-the-LAN
# case, measured on presence rather than input. Either timeout is enough on its own.
# Also 0 / omit to disable (as it is on the Mac, which must never shut itself down).
disconnect_exit_secs = 1800

[[clients]]
hostname = "my-mac.local"          # mDNS name of the Mac
# ips = [ "192.168.x.x" ]          # optional static LAN address(es) if mDNS is flaky
position = "right"
activate_on_startup = true

[authorized_fingerprints]
# the Mac's TLS fingerprint (so it may send input to this desktop)
"00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff:00:11" = "my-mac"
```

> Earlier one-way notes said `capture_backend = "dummy"` was required — that was
> only true for the emulation-only build. With `libei_capture` compiled in, the
> real `input-capture-portal` backend is present and auto-selected; drop the
> `dummy` override.

Get this desktop's fingerprint (to authorize on the Mac) with:
```sh
openssl x509 -in ~/.config/lan-mouse/lan-mouse.pem -outform DER \
  | sha256sum | cut -d' ' -f1 | sed 's/../&:/g; s/:$//'
```

## 5. Auto-start (systemd --user, tied to the graphical session)

`~/.config/systemd/user/lan-mouse.service`
```
[Unit]
Description=Lan Mouse
After=graphical-session.target
BindsTo=graphical-session.target
[Service]
ExecStart=/usr/local/bin/lan-mouse daemon
Restart=on-failure
[Install]
WantedBy=graphical-session.target
```
Enable:
```sh
systemctl --user daemon-reload
systemctl --user enable --now lan-mouse.service
loginctl enable-linger "$USER"
```

## 6. Portal permissions

The bidirectional build uses these two GNOME portals (the clipboard portal is
**not used at all** — text transfer is portal-free, see §10):

| Direction | Portal | Persists? |
|-----------|--------|-----------|
| Mac → desktop (emulation) | RemoteDesktop **v2** | ✅ Restore token saved to `~/.cache/lan-mouse/remote-desktop.token`; silent after first grant. |
| desktop → Mac (capture)   | InputCapture **v1** | ⚠️ Re-prompts. GNOME shows an "allow remote control" dialog on each session start / service restart. |

> **The InputCapture reprompt is back.** Because the desktop captures again
> (that's what makes the desktop→Mac direction work), the GNOME "allow remote
> control" dialog appears every time capture starts — there's no restore token
> for InputCapture v1. Approve it and capture comes up (`using capture backend:
> input-capture-portal` in the log). This was the trade-off of going
> bidirectional; the one-way build avoided it by not capturing at all. The
> RemoteDesktop (emulation) side stays silent across reboots via its restore
> token.
>
> **You don't need capture to get the pointer back.** Crossing *from* the
> desktop to the Mac needs capture, but returning the pointer the Mac already
> sent over does not: the desktop tracks the emulated cursor from the known entry
> point (`src/cursor_track.rs`) and asks the Mac to take it back once you shove
> it ~24 px past the edge it came in through. That path is pure emulation, so it
> works with capture off, denied, or torn down — the cursor can't get stranded
> here. It needs to know where the edge is, which it reads from gnome-shell
> (§4); if that query fails and `screen_width`/`screen_height` aren't set
> either, the desktop won't guess, and capture is the only way back. Check the
> `screen layout:` line in the log if the cursor comes back too early — a layout
> that's a monitor short puts the "edge" in the middle of the desktop. A monitor
> that is *asleep* is absent from gnome-shell's answer, which is why the layout
> is re-read on every `MonitorsChanged` rather than only at startup.
>
> Two guards keep that dialog from becoming a prompt storm:
> - `capture_on_startup = false` (§4) — capture idles at boot and never asks
>   until you run `lan-mouse cli enable-capture`.
> - Dismissing the dialog is treated as a decision, not a failure: capture goes
>   back to idle instead of re-requesting on the 2 s retry timer. Re-requesting
>   is what previously reopened the dialog every 2 s until gnome-shell wedged.

## 7. Resilience — self-healing & network drops

The desktop side self-heals the same way the Mac does (see
[`macos-setup.md`](macos-setup.md) §7 for the full picture). Desktop-specific
points:

- **Emulation self-heal** (`src/emulation.rs`, 2 s retry): GNOME tears down the
  libei/EIS emulation stream after the session sits idle. The task recreates it
  within ~2 s, so the first Mac→desktop cross after a long idle may bounce once
  and then work — instead of staying dead until a restart.
- **Capture self-heal** (`src/capture.rs`, 2 s retry): if the InputCapture
  session drops, capture retries on the same loop — *except* when the user
  dismissed the permission dialog, which stops the retries (see §6).
- **Portal-free return path** (`src/cursor_track.rs`): the desktop can always
  hand the pointer back to whoever sent it, without a capture session — see §6.
  Covered by the handoff tests in `src/handoff_test.rs`.
- **Peer watchdog** (`src/emulation.rs`): if the desktop stops hearing from a
  connected peer for >1 s it releases that peer's held keys (`releasing keys:
  <addr> not responding`), so a mid-stream network drop can't leave a modifier
  stuck down on the desktop.
- The Mac is the machine that moves between networks; when it drops off the LAN
  the desktop simply stops receiving, and reconnects on the next crossing. No
  restart needed on either side.

### Screensaver, lock and the idle exit

Running at all costs this desktop its screensaver. While a peer is connected the
daemon holds an `org.freedesktop.ScreenSaver` inhibitor (`src/idle_inhibit.rs`,
session bus — deliberately not the Inhibit portal, which has crashed and wedged
input) because a lock tears down the libei stream and GNOME refuses to recreate
it while locked: input then streams into a no-op until a restart.

The inhibitor is scoped to peer *presence*, not to the daemon's lifetime
(`src/service.rs`, `update_inhibitor`): a connected peer can cross at any moment,
so the display has to stay up for it, but a daemon with nothing attached — the
Mac's lid shut, or off the LAN — must not keep this desktop awake for nothing. It
is taken on the peer's DTLS handshake (`EmulationEvent::Connected`, before the
first crossing) and dropped when the last peer goes, ~1s after a silent one
vanishes. Deliberately *not* dropped when emulation flaps disabled — that happens
routinely in the self-heal loop, and releasing on each flap would reopen the gap.

On top of that the daemon shuts itself down when it isn't being used, handing the
libei session back to GNOME (and taking the "locked ⇒ black hole" failure mode
with it — the next crossing gets a fresh process). Two independent timeouts, both
in §4, either one enough on its own (`src/service.rs`, `should_idle_exit`):

- **`idle_exit_secs`** — nothing has *driven* this desktop for that long, meaning
  no peer mid-session (between `Enter` and `Leave`/watchdog timeout) and no remote
  input (`EmulationEvent::Activity`, rate limited to one per second in
  `src/emulation.rs`). Catches the Mac left awake with the cursor parked here.
- **`disconnect_exit_secs`** — no peer has been *connected* at all for that long.
  Presence, not input: a connected Mac pings every 500ms whatever its user is
  doing (`ping_pong` in `src/connect.rs`), so this only fires once it really went
  away. Tracked by `PeerPresence` in `src/service.rs` — event-driven for inbound
  connections, polled on the 30s housekeeping tick for outbound ones.

Two deliberate exceptions apply to both: the timeouts are opt-in (absent ⇒ never
exit, so the Mac side is unaffected), and an **armed input capture keeps the
daemon up** — you paid for that portal grant with a dialog and it can't be
persisted (§6), so exiting would silently throw it away.

> **The daemon does not come back on its own yet.** A stopped daemon isn't
> listening, so pushing the cursor at the shared edge does nothing until
> something starts it (`systemctl --user start lan-mouse`, or the tray). The
> intended fix is a `lan-mouse.socket` unit so systemd holds the UDP port and
> starts the service on the Mac's first packet; that needs the DTLS listener in
> `src/listen.rs` to adopt an inherited fd instead of binding its own. Until then
> either leave both timeouts unset or accept the manual start.

> **The lock window moved with the inhibitor.** Between the last peer leaving and
> the daemon exiting, GNOME is free to lock — and if the Mac reconnects into a
> locked session, input goes nowhere until this desktop is unlocked, because the
> libei stream can't be recreated there. Keeping `idle_exit_secs` set bounds that
> window: in practice the idle timeout fires first and the process is gone before
> the lock matters.

## 8. Source patches in this fork

See [`macos-setup.md`](macos-setup.md) §8 for the full description. All of them
affect this desktop's receiver behaviour:

- **Emulation self-heal** (`src/emulation.rs`): auto-retry emulation after the
  compositor closes an idle libei/EIS stream, instead of staying disabled.
- **Idle exit** (`src/service.rs`, `src/config.rs`): `idle_exit_secs` shuts the
  daemon down when nothing is driving this desktop, so the screensaver can run —
  see §7. Fed by two new upward events from `src/emulation.rs`: `Left` (a peer
  handed the cursor back, emitted on the peer's `Leave` *and* on the two releases
  we initiate ourselves, since a `Leave` can be lost) and rate-limited
  `Activity`.
- **Connection-scoped shutdown and inhibition** (`src/service.rs`,
  `src/config.rs`): `disconnect_exit_secs` exits the daemon once no peer has been
  connected for that long, and the screensaver inhibitor is held only while one is
  — so the grace period before the exit can't keep this desktop awake. See §7.
- **Ctrl ↔ Super swap** (`SWAP_CTRL_SUPER`): ⌘ from the Mac acts as Ctrl here
  (Deskflow `ctrl = super` equivalent).
- **Invert scroll** (`INVERT_SCROLL`): fixes reversed wheel direction from the
  macOS sender.

The last two are compile-time consts in `input-emulation/src/remap.rs` (a pure,
unit-tested module — see `cargo test -p input-emulation`); flip them there and
rebuild.

## 9. Top-bar status icon (optional, Deskflow-style)

Small Ayatana AppIndicator (Python, `python3-gi` + `AyatanaAppIndicator3`) at
`/usr/local/bin/lan-mouse-indicator`, autostarted via
`~/.config/autostart/lan-mouse-indicator.desktop`. Polls the service every 3s
(green = running, red = stopped). Requires
`gnome-extensions enable ubuntu-appindicators@ubuntu.com`.

The source of truth is [`linux-indicator/lan-mouse-indicator`](linux-indicator/lan-mouse-indicator)
in the repo — edit there, then reinstall with
`sudo install -m755 linux-indicator/lan-mouse-indicator /usr/local/bin/`.

Menu: **Start** / **Stop** the service, **Send clipboard → peer** / **Paste
received text** (text transfer, see §10), **View logs**, **Quit indicator**.

- **Start** and **Stop** replace the old single **Restart** entry, and each is
  greyed out when it doesn't apply, so the menu doubles as a status readout.
- The stopped state uses a bundled icon,
  [`linux-indicator/lan-mouse-stopped.svg`](linux-indicator/lan-mouse-stopped.svg),
  installed alongside the script with
  `sudo install -m644 linux-indicator/lan-mouse-stopped.svg /usr/local/share/icons/`.
  The generic `dialog-error` it replaced was indistinguishable from every other
  failing tray icon. If the file is missing the indicator shows no stopped icon
  at all, so install both together.

- **View logs** opens the journal (`journalctl --user -u lan-mouse.service -f`)
  in a terminal emulator. The earlier version launched `journalctl` with no
  terminal, so under Wayland its output went nowhere and the button did nothing;
  it now wraps the command in `gnome-terminal` (falling back to konsole / xterm).
- The text-transfer buttons shell out to **`wl-clipboard`** (`wl-paste` /
  `wl-copy`) under Wayland, or **`xclip`**/**`xsel`** under X11 — the
  indicator picks the tool at runtime from `$XDG_SESSION_TYPE` /
  `$WAYLAND_DISPLAY`, so it keeps working if the desktop session type
  changes. Install whichever applies: `sudo apt install wl-clipboard` or
  `sudo apt install xclip`.

## 10. Text transfer (portal-free) — replaces the old clipboard sync

The old automatic clipboard sync is **removed**. It rode GNOME 46's
`org.freedesktop.portal.Clipboard` on the **same** `xdg-desktop-portal` D-Bus
connection as the InputCapture and RemoteDesktop (libei) sessions, so when a
clipboard call crashed `xdg-desktop-portal-gnome` (a self-read of our own
selection, or a `selection_write` for a local paste, failing with `Failed to
append fd: Message recipient disconnected from message bus`), it took capture and
emulation down with it — mutter kept an orphaned input grab and the desktop's own
keyboard and mouse froze. It locked up input on **both** machines twice before it
was ripped out. (If you ever hit a stuck portal grab again for any reason, the
recovery is `systemctl --user restart xdg-desktop-portal-gnome`.)

In its place is an **explicit, portal-free** text transfer driven from the tray
(§9) — the daemon never talks to the clipboard portal at all:

- **Send clipboard → peer**: the tray reads the local clipboard (no portal —
  `wl-paste` under Wayland, `xclip`/`xsel` under X11, auto-detected) and pipes
  it to `lan-mouse cli send-text`, which forwards the text to the peer over
  the existing encrypted link.
- On receipt, the daemon writes the text to
  `$XDG_RUNTIME_DIR/lan-mouse-inbox` — a plain file, never the clipboard. The
  indicator polls that file and **auto-copies new text onto the local clipboard**
  (`wl-copy` or `xclip`/`xsel`, same auto-detection, ~3 s), with a
  notification — so you Send on one machine and paste (Ctrl+V) on the other.

The daemon never touches the clipboard (the tray does the read/write itself),
so it can never crash the portal or lock input. Install `wl-clipboard`
(`sudo apt install wl-clipboard`) for Wayland, or `xclip` (`sudo apt install
xclip`) for X11. The KVM itself is unaffected either way.
