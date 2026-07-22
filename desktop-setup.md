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
# this desktop's screen resolution — lets the cursor enter at the crossing
# point instead of resuming its last position (libei can only position via a
# relative "corner-pin", which needs the size). Omit both to keep the old
# resume-last-position behaviour.
screen_width = 2560
screen_height = 1440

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
> (that's what makes the desktop→Mac direction work), you'll see the GNOME
> "allow remote control" dialog once per reboot / service restart. Approve it and
> capture comes up (`using capture backend: input-capture-portal` in the log).
> This was the trade-off of going bidirectional; the one-way build avoided it by
> not capturing at all. The RemoteDesktop (emulation) side stays silent across
> reboots via its restore token.

## 7. Resilience — self-healing & network drops

The desktop side self-heals the same way the Mac does (see
[`macos-setup.md`](macos-setup.md) §7 for the full picture). Desktop-specific
points:

- **Emulation self-heal** (`src/emulation.rs`, 2 s retry): GNOME tears down the
  libei/EIS emulation stream after the session sits idle. The task recreates it
  within ~2 s, so the first Mac→desktop cross after a long idle may bounce once
  and then work — instead of staying dead until a restart.
- **Capture self-heal** (`src/capture.rs`, 2 s retry): if the InputCapture
  session drops, capture retries on the same loop.
- **Peer watchdog** (`src/emulation.rs`): if the desktop stops hearing from a
  connected peer for >1 s it releases that peer's held keys (`releasing keys:
  <addr> not responding`), so a mid-stream network drop can't leave a modifier
  stuck down on the desktop.
- The Mac is the machine that moves between networks; when it drops off the LAN
  the desktop simply stops receiving, and reconnects on the next crossing. No
  restart needed on either side.

## 8. Source patches in this fork

See [`macos-setup.md`](macos-setup.md) §8 for the full description. All three
affect this desktop's receiver behaviour:

- **Emulation self-heal** (`src/emulation.rs`): auto-retry emulation after the
  compositor closes an idle libei/EIS stream, instead of staying disabled.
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

Menu: **Restart** / **Stop** the service, **View logs**, **Send clipboard →
peer** / **Paste received text** (text transfer, see §10), **Quit indicator**.

- **View logs** opens the journal (`journalctl --user -u lan-mouse.service -f`)
  in a terminal emulator. The earlier version launched `journalctl` with no
  terminal, so under Wayland its output went nowhere and the button did nothing;
  it now wraps the command in `gnome-terminal` (falling back to konsole / xterm).
- The text-transfer buttons shell out to **`wl-clipboard`** (`wl-paste` /
  `wl-copy`), so install it: `sudo apt install wl-clipboard`.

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

- **Send clipboard → peer**: the tray reads the Wayland clipboard with
  `wl-paste` (no portal) and pipes it to `lan-mouse cli send-text`, which
  forwards the text to the peer over the existing encrypted link.
- On receipt, the daemon writes the text to
  `$XDG_RUNTIME_DIR/lan-mouse-inbox` — a plain file, never the clipboard. The
  indicator polls that file and **auto-copies new text onto the local clipboard**
  with `wl-copy` (~3 s), with a notification — so you Send on one machine and
  paste (Ctrl+V) on the other.
- **Paste received text**: a manual fallback that re-copies the inbox file onto
  the clipboard.

The daemon never touches the clipboard (the tray does the `wl-paste`/`wl-copy`),
so it can never crash the portal or lock input. Install `wl-clipboard`
(`sudo apt install wl-clipboard`). The KVM itself is unaffected either way.
