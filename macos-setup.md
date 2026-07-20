# Lan Mouse — headless auto-start setup (macOS) + two-machine overview

Notes for running lan-mouse **completely headless** on a Mac as a replacement
for Deskflow, sharing mouse/keyboard **one-way** to a Linux desktop (GNOME /
Wayland): the Mac captures and sends; you return the cursor to the Mac with the
release bind (there is no desktop→Mac capture in this fork).

In this example the Linux desktop (`linux-desktop`, GNOME 46 / Wayland) sits to
the **left** of the Mac (`my-mac`, Apple Silicon, macOS 15) — mirror the
positions to match your own layout.

```
  linux-desktop (Linux/GNOME)       |      my-mac (macOS)
        cross into the desktop  <---------  [ left edge of the Mac ]
        return: press the release bind (no desktop→Mac capture)
```

Substitute your own hostnames throughout. Nothing here except the source
patches (§7) lives in the repo — the rest are machine-level changes recorded
for reproducibility. The Linux side is documented in
[`desktop-setup.md`](desktop-setup.md).

## 1. Headless release build

This fork has no GTK and no default features; the macOS capture backend
compiles unconditionally for the `macos` target, so a plain release build
yields a working headless daemon:

```sh
rustup default stable            # if Rust isn't installed: https://rustup.rs
cargo build --release
```

The `daemon` subcommand runs as a pure background service (no menu-bar icon, no
Dock icon). The Mac only captures — it never emulates (its emulation backend is
`dummy`, unused).

## 2. Install

```sh
mkdir -p ~/.local/bin
cp -f target/release/lan-mouse ~/.local/bin/lan-mouse
```

> Rebuilding changes the binary's code signature hash, which invalidates the
> macOS TCC grants in §4 — you'd have to re-add them after a rebuild. Prefer
> putting receiver-side tweaks on the Linux box (see §7) to avoid re-granting.

## 3. Config

`~/.config/lan-mouse/config.toml` — the desktop is a client to the **left**,
armed on startup (required for headless — there's no GUI to click "activate").
In this one-way setup the Mac only *sends*, so the `[authorized_fingerprints]`
block below is optional (nothing connects back to the Mac); keep it only if you
later go bidirectional.

```toml
port = 4242
release_bind = [ "KeyLeftCtrl", "KeyLeftShift", "KeyLeftMeta", "KeyLeftAlt" ]

[[clients]]
hostname = "linux-desktop.local"   # mDNS name of the desktop
# ips = [ ... ]                     # optional: add LAN address(es) if mDNS is flaky
position = "left"
activate_on_startup = true

[authorized_fingerprints]
# the desktop's TLS fingerprint, so it can push the cursor back to the Mac
"00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff:00:11" = "linux-desktop"
```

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
`.local` folder). After granting, restart the daemon so it picks them up:

```sh
launchctl kickstart -k gui/$(id -u)/de.feschber.LanMouse
```

A healthy log (`~/Library/Logs/lan-mouse.log`) shows
`Enabling CGEvent tap` / `using capture backend: MacOS` /
`using emulation backend: macos` and **no** "accessibility permission is
required" warnings.

## 5. Auto-start (LaunchAgent)

`~/Library/LaunchAgents/de.feschber.LanMouse.plist` runs `lan-mouse daemon` at
login (`RunAtLoad` + `KeepAlive`, `ProcessType=Interactive` so it runs in the
GUI session), logging to `~/Library/Logs/lan-mouse.log`. Load it with:

```sh
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/de.feschber.LanMouse.plist
```

## 6. Fingerprint exchange (mutual authorization)

lan-mouse is peer-to-peer and DTLS-encrypted; each side must authorize the
other's cert fingerprint:

- The Mac authorizes the desktop's fingerprint (in the config above, or
  `lan-mouse cli authorize-key "linux-desktop" <fp>` while the daemon runs).
- The desktop authorizes this Mac's fingerprint
  (`lan-mouse cli authorize-key "my-mac" <mac-fp>` on the desktop).

Without both, the connecting side gets `Alert is Fatal or Close Notify`.

## 7. Source changes in this fork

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
there.

### b. Ctrl ↔ Super swap — `input-emulation/src/libei.rs`

Mirrors the old Deskflow `ctrl = super` per-screen remap: on the Linux receiver,
emulated `Ctrl` and `Super/Meta` key codes are swapped (`maybe_swap_ctrl_super`,
gated by `const SWAP_CTRL_SUPER`). So ⌘ on the Mac acts as Ctrl on the desktop
and Ctrl acts as Super. Only the discrete `Key` events need remapping — the
libei backend ignores `KeyboardEvent::Modifiers`.

### c. Invert scroll direction — `input-emulation/src/libei.rs`

macOS "natural" scrolling sends the opposite sign to what libei/Linux expects,
so the wheel felt reversed on the desktop. Emulated `Axis` / `AxisDiscrete120`
values are negated (`const INVERT_SCROLL`).

> Both (b) and (c) are receiver-side, now defined as pure, unit-tested consts
> in `input-emulation/src/remap.rs`, so they only affect what the Linux desktop
> emulates from remote input — the Mac's own input is untouched.

## Cutover from Deskflow

If migrating from Deskflow, disable its server LaunchAgent
(`~/Library/LaunchAgents/org.deskflow.server.plist` → `.disabled`) and quit the
running app so the two don't both grab the shared edge:

```sh
osascript -e 'quit app "Deskflow"'   # or: pkill -x Deskflow; pkill -f deskflow-core
```

## Fully headless, no reprompts

The one-way **Mac→desktop** direction is fully headless: the desktop's
RemoteDesktop portal v2 persists a restore token, so it stays silent across
reboots and restarts. Because the desktop no longer captures, the old GNOME
**InputCapture portal v1** reprompt-per-reboot is gone entirely. See
[`desktop-setup.md`](desktop-setup.md).
