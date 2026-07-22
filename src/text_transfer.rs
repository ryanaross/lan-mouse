//! Portal-free text transfer.
//!
//! Replaces the old auto-sync clipboard (which crashed the GNOME portal and
//! locked up input — see `desktop-setup.md` §10). The daemon never touches the
//! OS clipboard: text pushed by a peer is written to an inbox file, and the
//! tray indicators read that file and put it on the clipboard on demand (via
//! `pbcopy` / `wl-copy`). Sending works the same way in reverse — the tray
//! reads the local clipboard and pipes it to `lan-mouse cli send-text`.

use lan_mouse_ipc::default_inbox_path;

/// Write text received from a peer to the inbox file the tray reads. Best
/// effort: a failure is logged and ignored (it must never affect input).
pub(crate) fn write_inbox(text: &str) {
    let path = match default_inbox_path() {
        Ok(p) => p,
        Err(e) => {
            log::warn!("text transfer: cannot determine inbox path: {e}");
            return;
        }
    };
    if let Err(e) = std::fs::write(&path, text) {
        log::warn!("text transfer: failed to write inbox {path:?}: {e}");
    } else {
        log::info!("text transfer: received {} bytes -> {path:?}", text.len());
    }
}
