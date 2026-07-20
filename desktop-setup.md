# Lan Mouse — headless auto-start setup (Linux desktop)

Notes for running lan-mouse on a Linux desktop (`linux-desktop`) as a
**bidirectional** peer with a Mac (`my-mac`). See [`macos-setup.md`](macos-setup.md)
for the Mac side and the overall layout. Substitute your own hostnames.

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

## 2. Headless release build (no GTK, no xtst deps)

```sh
cargo build --release --no-default-features \
  --features layer_shell_capture,libei_capture,libei_emulation,wlroots_emulation,rdp_emulation
```
Drops `gtk` (libadwaita) and the `x11_*` features (need libxtst-dev). With no
`gtk` feature, the `daemon` subcommand runs purely as a background service.

## 3. Global install

```sh
sudo install -m755 target/release/lan-mouse /usr/local/bin/lan-mouse
```

## 4. Config (bidirectional)

`~/.config/lan-mouse/config.toml` — the Mac is a client to the **right**, and
capture is enabled (no `capture_backend = "dummy"`) so the cursor can cross the
right edge back to the Mac:

```toml
port = 4242
release_bind = [ "KeyLeftCtrl", "KeyLeftShift", "KeyLeftMeta", "KeyLeftAlt" ]

# capture_backend intentionally unset -> auto-select libei (GNOME InputCapture
# portal) for the desktop -> Mac direction.

[[clients]]
position = "right"
hostname = "my-mac.local"          # mDNS name of the Mac
# ips = [ ... ]                     # optional: add LAN address(es) if mDNS is flaky
activate_on_startup = true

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

## 6. Portal permissions (the important caveat)

lan-mouse uses **two** GNOME portals here, and they behave very differently:

| Direction | Portal | Persists? |
|-----------|--------|-----------|
| Mac → desktop (emulation) | RemoteDesktop **v2** | ✅ Restore token saved to `~/.cache/lan-mouse/remote-desktop.token`; silent after first grant. |
| desktop → Mac (capture) | InputCapture **v1** | ❌ No restore-token mechanism at all — GNOME re-prompts on every capture-session creation. |

So after each **desktop reboot** (or `systemctl --user restart lan-mouse`) GNOME
shows the "allow remote control / capture input" dialog once; approve it and the
desktop → Mac direction works for that session. There is no way to persist it
with the InputCapture portal v1 (Deskflow avoids this by doing capture over the
RemoteDesktop/EIS receiver path instead). Avoid unnecessary service restarts to
avoid re-prompting.

## 7. Source patches in this fork

See [`macos-setup.md`](macos-setup.md) §7 for the full description. Two of the
three affect this desktop's receiver behaviour (both const-gated at the top of
`input-emulation/src/libei.rs`):

- **Emulation self-heal** (`src/emulation.rs`): auto-retry emulation after the
  compositor closes an idle libei/EIS stream, instead of staying disabled.
- **Ctrl ↔ Super swap** (`SWAP_CTRL_SUPER`): ⌘ from the Mac acts as Ctrl here
  (Deskflow `ctrl = super` equivalent).
- **Invert scroll** (`INVERT_SCROLL`): fixes reversed wheel direction from the
  macOS sender.

## 8. Top-bar status icon (optional, Deskflow-style)

Small Ayatana AppIndicator (Python, `python3-gi` + `AyatanaAppIndicator3`) at
`/usr/local/bin/lan-mouse-indicator`, autostarted via
`~/.config/autostart/lan-mouse-indicator.desktop`. Polls the service every 3s
(green = running, red = stopped) with a Restart/Stop/Logs/Quit menu. Requires
`gnome-extensions enable ubuntu-appindicators@ubuntu.com`.
