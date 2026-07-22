# lan-mouse menu-bar indicator (macOS)

A tiny native `NSStatusItem` agent — the macOS parity of the Linux Ayatana
AppIndicator (`desktop-setup.md` §9). It shows whether the headless lan-mouse
LaunchAgent is running and offers a small menu:

- **status line** — `lan-mouse: running` / `stopped`, refreshed every 3 s
- **Start / Stop / Restart** — via `launchctl` on `de.feschber.LanMouse`
- **View logs** — opens `~/Library/Logs/lan-mouse.log` in Console
- **Send clipboard → peer** — `pbpaste | lan-mouse cli send-text` (portal-free
  text transfer; the daemon never touches the clipboard)
- **Paste received text** — copies the last text a peer sent
  (`~/Library/Caches/lan-mouse-inbox`) onto the clipboard
- **Quit indicator**

The icon is green when the daemon is running, red when it is stopped.

## Build & install

Needs the Swift toolchain (Xcode Command Line Tools — already present if you can
build the daemon). One command builds the `.app`, installs it to
`~/Applications`, and registers a login LaunchAgent:

```sh
./mac-indicator/build.sh
```

Re-run it after editing `lan-mouse-indicator.swift` to rebuild and reload.

## Paths it assumes

- daemon binary: `~/.local/bin/lan-mouse`
- daemon LaunchAgent label: `de.feschber.LanMouse`, plist at
  `~/Library/LaunchAgents/de.feschber.LanMouse.plist`
- log: `~/Library/Logs/lan-mouse.log`
- text-transfer inbox: `~/Library/Caches/lan-mouse-inbox`

Edit the constants at the top of `lan-mouse-indicator.swift` if yours differ.
