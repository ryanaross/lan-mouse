# Lan Mouse — headless auto-start setup (Linux desktop)

Notes for running lan-mouse on a Linux desktop (`linux-desktop`) as the
**receiver** in a one-way link from a Mac (`my-mac`): the Mac captures, this
desktop emulates. See [`macos-setup.md`](macos-setup.md) for the Mac side and
the overall layout. Substitute your own hostnames.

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

## 2. Headless release build (libei emulation only)

```sh
cargo build --release --features libei_emulation
```
This fork is headless and one-way: the desktop only *emulates* (via libei / the
GNOME RemoteDesktop portal), so `libei_emulation` is the only feature it needs.
GTK, X11/xtst, wlroots and every capture backend are gone. The `daemon`
subcommand runs purely as a background service.

## 3. Global install

```sh
sudo install -m755 target/release/lan-mouse /usr/local/bin/lan-mouse
```

## 4. Config (one-way receiver)

`~/.config/lan-mouse/config.toml` — the desktop only *receives*: it defines no
clients (it never captures or connects) and just authorizes the Mac's
fingerprint so it accepts the Mac's connection. `capture_backend = "dummy"` is
**required** — this build has no real capture backend on Linux, so without it
the daemon errors with "no backend available":

```toml
port = 4242
release_bind = [ "KeyLeftCtrl", "KeyLeftShift", "KeyLeftMeta", "KeyLeftAlt" ]

# no real capture backend exists on the Linux build; dummy = "never capture"
capture_backend = "dummy"
# emulation auto-selects libei; uncomment to pin it explicitly:
# emulation_backend = "libei"

# No [[clients]] — the desktop does not initiate anything.

[authorized_fingerprints]
# the Mac's TLS fingerprint (so it may send input to this desktop)
"00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff:00:11" = "my-mac"
```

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

This one-way build uses a **single** GNOME portal:

| Direction | Portal | Persists? |
|-----------|--------|-----------|
| Mac → desktop (emulation) | RemoteDesktop **v2** | ✅ Restore token saved to `~/.cache/lan-mouse/remote-desktop.token`; silent after first grant. |

Because the desktop no longer captures, the old **InputCapture portal v1**
reprompt — a GNOME "allow remote control" dialog after every reboot / service
restart — is **gone**. First run still shows the RemoteDesktop grant once; after
that the restore token keeps it silent across reboots and restarts.

## 7. Source patches in this fork

See [`macos-setup.md`](macos-setup.md) §7 for the full description. All three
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

## 8. Top-bar status icon (optional, Deskflow-style)

Small Ayatana AppIndicator (Python, `python3-gi` + `AyatanaAppIndicator3`) at
`/usr/local/bin/lan-mouse-indicator`, autostarted via
`~/.config/autostart/lan-mouse-indicator.desktop`. Polls the service every 3s
(green = running, red = stopped) with a Restart/Stop/Logs/Quit menu. Requires
`gnome-extensions enable ubuntu-appindicators@ubuntu.com`.
