// Menu-bar status indicator for the headless lan-mouse LaunchAgent on macOS.
//
// The macOS parity of the Linux Ayatana AppIndicator (see desktop-setup.md §9):
// a small NSStatusItem agent (LSUIElement, no Dock icon) that shows whether the
// daemon is running and offers Start / Stop / Restart / View logs, plus the
// portal-free text-transfer buttons (Send clipboard / Paste received).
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
        menu.addItem(action("Paste received text", #selector(pasteReceived)))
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
        sh("pbcopy < '\(inboxPath)'")
        let n = (try? String(contentsOfFile: inboxPath, encoding: .utf8))?.count ?? 0
        notify("received \(n) chars → clipboard")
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
        button.contentTintColor = running ? .systemGreen : .systemRed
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
        // read the local clipboard (no portal) and push it to the peer
        let clip = shOut("pbpaste")
        if clip.isEmpty {
            notify("clipboard is empty — nothing to send")
            return
        }
        sh("pbpaste | '\(binPath)' cli send-text")
        notify("sent \(clip.count) chars → peer")
    }

    @objc func pasteReceived() {
        // manual fallback: normally received text is auto-copied on arrival
        if FileManager.default.fileExists(atPath: inboxPath) {
            sh("pbcopy < '\(inboxPath)'")
            notify("received text → clipboard")
        } else {
            notify("no received text yet")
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
