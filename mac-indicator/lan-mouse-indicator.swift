// Menu-bar status indicator for the headless lan-mouse LaunchAgent on macOS.
//
// The macOS parity of the Linux Ayatana AppIndicator (see desktop-setup.md §9):
// a small NSStatusItem agent (LSUIElement, no Dock icon) that shows whether the
// daemon is running and offers Start / Stop / Restart / View logs, plus the
// portal-free "Send clipboard → peer" action (received text is auto-copied on
// arrival, see autoCopyNewInbox).
//
// Build & install: see mac-indicator/README.md.

import Cocoa

let uid = getuid()
let label = "de.feschber.LanMouse"
let home = FileManager.default.homeDirectoryForCurrentUser.path
let logPath = "\(home)/Library/Logs/lan-mouse.log"
let binPath = "\(home)/.local/bin/lan-mouse"
let inboxPath = "\(home)/Library/Caches/lan-mouse-inbox"
let plistPath = "\(home)/Library/LaunchAgents/\(label).plist"
let serviceTarget = "gui/\(uid)/\(label)"
let domainTarget = "gui/\(uid)"
let indicatorLog = "\(home)/Library/Logs/lan-mouse-indicator.log"

/// Append a line to the indicator's own log (the daemon log is separate).
func logLine(_ msg: String) {
    let line = "\(ISO8601DateFormatter().string(from: Date())) \(msg)\n"
    guard let data = line.data(using: .utf8) else { return }
    if let fh = FileHandle(forWritingAtPath: indicatorLog) {
        fh.seekToEndOfFile()
        fh.write(data)
        try? fh.close()
    } else {
        try? line.write(toFile: indicatorLog, atomically: true, encoding: .utf8)
    }
}


/// Run a command via `/bin/sh -c`, detached; errors are logged to stderr.
@discardableResult
func sh(_ command: String) -> Bool {
    let p = Process()
    p.launchPath = "/bin/sh"
    p.arguments = ["-c", command]
    do {
        try p.run()
        p.waitUntilExit()
        return p.terminationStatus == 0
    } catch {
        FileHandle.standardError.write("lan-mouse-indicator: `\(command)` failed: \(error)\n".data(using: .utf8)!)
        return false
    }
}

/// Capture stdout of a command run via `/bin/sh -c`.
func shOut(_ command: String) -> String {
    let p = Process()
    p.launchPath = "/bin/sh"
    p.arguments = ["-c", command]
    let pipe = Pipe()
    p.standardOutput = pipe
    p.standardError = FileHandle.nullDevice
    do {
        try p.run()
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        p.waitUntilExit()
        return String(data: data, encoding: .utf8) ?? ""
    } catch {
        return ""
    }
}

/// The daemon is "running" when launchd reports its service state as running.
func isRunning() -> Bool {
    let out = shOut("launchctl print \(serviceTarget) 2>/dev/null")
    return out.contains("state = running")
}

/// Post a macOS notification (visible feedback for the text-transfer actions).
func notify(_ message: String) {
    let p = Process()
    p.launchPath = "/usr/bin/osascript"
    p.arguments = ["-e", "display notification \"\(message)\" with title \"lan-mouse\""]
    try? p.run()
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    var statusItem: NSStatusItem!
    var stateItem: NSMenuItem!
    var timer: Timer?
    // last inbox mtime we auto-copied, so we react only to newly received text
    var lastInboxMtime: Date?

    func applicationDidFinishLaunching(_ notification: Notification) {
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)

        let menu = NSMenu()
        stateItem = NSMenuItem(title: "lan-mouse: …", action: nil, keyEquivalent: "")
        stateItem.isEnabled = false
        menu.addItem(stateItem)
        menu.addItem(.separator())
        menu.addItem(action("Start", #selector(start)))
        menu.addItem(action("Stop", #selector(stop)))
        menu.addItem(action("Restart", #selector(restart)))
        menu.addItem(action("View logs", #selector(viewLogs)))
        menu.addItem(.separator())
        menu.addItem(action("Send clipboard → peer", #selector(sendText)))
        menu.addItem(.separator())
        menu.addItem(action("Quit indicator", #selector(quit)))
        statusItem.menu = menu

        update()
        timer = Timer.scheduledTimer(timeInterval: 3, target: self, selector: #selector(update),
                                     userInfo: nil, repeats: true)
    }

    private func action(_ title: String, _ selector: Selector) -> NSMenuItem {
        let item = NSMenuItem(title: title, action: selector, keyEquivalent: "")
        item.target = self
        return item
    }

    /// When the daemon writes newly received text to the inbox, copy it onto
    /// the local clipboard (pbcopy — no portal) so the transfer feels
    /// automatic. Skips the first poll so stale text isn't re-copied at launch.
    func autoCopyNewInbox() {
        guard let attrs = try? FileManager.default.attributesOfItem(atPath: inboxPath),
              let mtime = attrs[.modificationDate] as? Date else { return }
        if lastInboxMtime == nil { lastInboxMtime = mtime; return }
        if mtime == lastInboxMtime { return }
        lastInboxMtime = mtime
        // Set the pasteboard IN-PROCESS (not `pbcopy`, which can fail from a
        // LaunchAgent context — same gotcha as pbpaste on send).
        guard let text = try? String(contentsOfFile: inboxPath, encoding: .utf8) else { return }
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString(text, forType: .string)
        logLine("recv: \(text.utf8.count) bytes -> clipboard")
        notify("received \(text.utf8.count) bytes → clipboard")
    }

    @objc func update() {
        let running = isRunning()
        stateItem.title = "lan-mouse: \(running ? "running" : "stopped")"
        autoCopyNewInbox()
        guard let button = statusItem.button else { return }
        let symbol = running ? "computermouse.fill" : "computermouse"
        let desc = running ? "lan-mouse running" : "lan-mouse stopped"
        if let image = NSImage(systemSymbolName: symbol, accessibilityDescription: desc) {
            image.isTemplate = true
            button.image = image
        } else {
            button.title = running ? "🟢" : "🔴"
        }
        // No contentTintColor: a tint defeats the template image's menu-bar
        // auto-adapt and forces a fixed (dark) color. Running/stopped is shown
        // by the filled-vs-outline symbol above, matching the other icons.
    }

    @objc func start() {
        sh("launchctl bootstrap \(domainTarget) '\(plistPath)'")
        update()
    }

    @objc func stop() {
        sh("launchctl bootout \(serviceTarget)")
        update()
    }

    @objc func restart() {
        // kickstart -k restarts if bootstrapped; otherwise bootstrap it
        if !sh("launchctl kickstart -k \(serviceTarget)") {
            sh("launchctl bootstrap \(domainTarget) '\(plistPath)'")
        }
        update()
    }

    @objc func viewLogs() {
        sh("open -a Console '\(logPath)'")
    }

    @objc func sendText() {
        // Read the clipboard IN-PROCESS via NSPasteboard rather than shelling
        // out to `pbpaste`: a `pbpaste` spawned from a launchd/LaunchAgent
        // context can return empty (no pasteboard session), which silently
        // aborted the send. Then pipe the text to the CLI over stdin.
        guard let clip = NSPasteboard.general.string(forType: .string), !clip.isEmpty else {
            logLine("send: clipboard empty or unreadable")
            notify("clipboard is empty — nothing to send")
            return
        }
        let bytes = clip.utf8.count
        logLine("send: clipboard \(bytes) bytes; invoking cli send-text")

        let p = Process()
        p.launchPath = "/bin/sh"
        p.arguments = ["-c", "'\(binPath)' cli send-text"]
        let stdin = Pipe()
        let outErr = Pipe()
        p.standardInput = stdin
        p.standardOutput = outErr
        p.standardError = outErr
        do {
            try p.run()
            stdin.fileHandleForWriting.write(clip.data(using: .utf8) ?? Data())
            stdin.fileHandleForWriting.closeFile()
            let data = outErr.fileHandleForReading.readDataToEndOfFile()
            p.waitUntilExit()
            let out = String(data: data, encoding: .utf8)?
                .trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            logLine("send: cli rc=\(p.terminationStatus) out=\(out)")
            if p.terminationStatus == 0 {
                notify("sent \(bytes) bytes → peer")
            } else {
                notify("send failed (rc \(p.terminationStatus)) — see log")
            }
        } catch {
            logLine("send: failed to launch cli: \(error)")
            notify("send failed to launch — see log")
        }
    }

    @objc func quit() {
        NSApp.terminate(nil)
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.accessory) // LSUIElement: menu-bar only, no Dock icon
let delegate = AppDelegate()
app.delegate = delegate
app.run()
