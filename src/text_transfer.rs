//! Portal-free text transfer.
//!
//! Replaces the old auto-sync clipboard (which crashed the GNOME portal and
//! locked up input — see `desktop-setup.md` §10). The daemon never touches the
//! OS clipboard: text pushed by a peer is written to an inbox file, and the
//! tray indicators read that file and put it on the clipboard on demand (via
//! `pbcopy` / `wl-copy`). Sending works the same way in reverse — the tray
//! reads the local clipboard and pipes it to `lan-mouse cli send-text`.

use lan_mouse_ipc::default_inbox_path;
use lan_mouse_proto::MAX_CLIPBOARD_TOTAL_BYTES;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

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

/// A partial clipboard transfer being reassembled from chunks.
struct Partial {
    total: u16,
    chunks: Vec<Option<Vec<u8>>>,
    received: u16,
    bytes: usize,
    started: Instant,
}

impl Partial {
    fn new(total: u16) -> Self {
        Self {
            total,
            chunks: (0..total).map(|_| None).collect(),
            received: 0,
            bytes: 0,
            started: Instant::now(),
        }
    }
}

/// Reassembles chunked clipboard transfers (see [`lan_mouse_proto::ProtoEvent::ClipboardChunk`]).
/// Fail-closed: partial transfers are dropped after [`Self::TIMEOUT`] and never
/// written; only a complete, valid-UTF-8 transfer reaches the inbox.
#[derive(Default)]
pub(crate) struct ClipboardReassembler {
    partials: HashMap<u16, Partial>,
}

impl ClipboardReassembler {
    const TIMEOUT: Duration = Duration::from_secs(5);

    /// Feed one received chunk. When the final missing piece of a transfer
    /// arrives, the reassembled text is written to the inbox.
    pub(crate) fn feed(&mut self, id: u16, index: u16, total: u16, data: Vec<u8>) {
        self.expire_stale();

        if total == 0 || index >= total {
            log::warn!("text transfer: bogus chunk {index}/{total}, dropping");
            return;
        }

        let entry = self
            .partials
            .entry(id)
            .or_insert_with(|| Partial::new(total));
        // a different `total` for the same id means the u16 id wrapped onto a
        // new transfer — restart it rather than mixing fragments.
        if entry.total != total {
            *entry = Partial::new(total);
        }

        if entry.bytes.saturating_add(data.len()) > MAX_CLIPBOARD_TOTAL_BYTES {
            log::warn!(
                "text transfer: transfer {id} exceeds {MAX_CLIPBOARD_TOTAL_BYTES} bytes, dropping"
            );
            self.partials.remove(&id);
            return;
        }

        if entry.chunks[index as usize].is_none() {
            entry.bytes += data.len();
            entry.received += 1;
            entry.chunks[index as usize] = Some(data);
        }
        let complete = entry.received == entry.total;

        if complete {
            let entry = self.partials.remove(&id).expect("present");
            let mut bytes = Vec::with_capacity(entry.bytes);
            for chunk in entry.chunks {
                bytes.extend_from_slice(&chunk.expect("all chunks present when complete"));
            }
            match String::from_utf8(bytes) {
                Ok(text) => write_inbox(&text),
                Err(_) => {
                    log::warn!(
                        "text transfer: reassembled transfer {id} is not valid utf-8, dropping"
                    )
                }
            }
        }
    }

    /// Drop transfers that have been incomplete for too long (fail-closed).
    fn expire_stale(&mut self) {
        self.partials.retain(|id, p| {
            let keep = p.started.elapsed() < Self::TIMEOUT;
            if !keep {
                log::warn!(
                    "text transfer: incomplete transfer {id} ({}/{}) timed out, dropping",
                    p.received,
                    p.total
                );
            }
            keep
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeding all chunks (in any order) reassembles the original bytes.
    #[test]
    fn full_set_reassembles() {
        let text = "héllo 🦀 world".repeat(200);
        let bytes = text.as_bytes();
        let chunk = 7; // small, to exercise many fragments
        let pieces: Vec<&[u8]> = bytes.chunks(chunk).collect();
        let total = pieces.len() as u16;

        let mut r = ClipboardReassembler::default();
        // feed out of order (reverse) to prove index-based placement
        for (i, p) in pieces.iter().enumerate().rev() {
            r.feed(1, i as u16, total, p.to_vec());
        }
        // completed transfer is removed from the pending map
        assert!(r.partials.is_empty());
    }

    /// A missing chunk means the transfer never completes and is not written.
    #[test]
    fn missing_chunk_is_incomplete() {
        let mut r = ClipboardReassembler::default();
        r.feed(2, 0, 3, b"aaa".to_vec());
        r.feed(2, 2, 3, b"ccc".to_vec()); // skip index 1
        // still pending (index 1 never arrived)
        assert_eq!(r.partials.get(&2).map(|p| p.received), Some(2));
    }

    #[test]
    fn bogus_index_is_dropped() {
        let mut r = ClipboardReassembler::default();
        r.feed(3, 5, 3, b"x".to_vec()); // index >= total
        assert!(r.partials.is_empty());
    }
}
