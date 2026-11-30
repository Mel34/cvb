//! Holds bracketed pastes until a complete CVB report can be excluded.
use std::time::{Duration, Instant};
use super::paste::{PASTE_END, PASTE_START};
const MAX_HELD: usize = 16 * 1024 * 1024;
const STALL: Duration = Duration::from_secs(30);

#[derive(Debug, Default)]
pub(crate) struct ReportPasteGuard {
    held: Vec<u8>,
    in_paste: bool,
    passthrough: bool,
    discarding: bool,
    deadline: Option<Instant>,
}
impl ReportPasteGuard {
    pub(crate) fn new() -> Self { Self::default() }
    pub(crate) fn poll_timeout_ms(&self, now: Instant) -> Option<u16> {
        let left = self.deadline?.saturating_duration_since(now);
        let ms = left.as_millis() + u128::from(left.subsec_nanos() % 1_000_000 != 0);
        Some(ms.max(1).min(u128::from(u16::MAX)) as u16)
    }
    pub(crate) fn feed(&mut self, bytes: &[u8], now: Instant) -> (Vec<u8>, bool) {
        let mut out = Vec::new();
        let mut suppressed = false;
        for &byte in bytes { self.held.push(byte); suppressed |= self.process(&mut out); }
        self.deadline = if self.held.is_empty() { None } else { Some(now + STALL) };
        (out, suppressed)
    }
    pub(crate) fn flush_if_due(&mut self, now: Instant) -> (Vec<u8>, bool) {
        if !self.deadline.is_some_and(|deadline| now >= deadline) { return (Vec::new(), false); }
        self.deadline = None;
        if self.in_paste && crate::clipboard::report_prefix_matches(self.held.strip_prefix(PASTE_START).unwrap_or(&self.held)) {
            crate::clipboard::restore_displaced_clipboard();
            let tail = partial_suffix(&self.held, PASTE_END);
            let suffix = self.held[self.held.len() - tail..].to_vec();
            self.held = suffix;
            self.in_paste = false; self.passthrough = false; self.discarding = true;
            return (Vec::new(), true);
        }
        let bytes = std::mem::take(&mut self.held);
        if self.in_paste { self.passthrough = true; }
        (bytes, false)
    }
    fn process(&mut self, out: &mut Vec<u8>) -> bool {
        if self.discarding {
            if let Some(end) = find(&self.held, PASTE_END) {
                self.held.drain(..end + PASTE_END.len());
                self.discarding = false;
                return self.process(out);
            }
            let keep = partial_suffix(&self.held, PASTE_END);
            let split = self.held.len() - keep;
            self.held.drain(..split);
            return false;
        }
        if self.passthrough {
            if self.held.ends_with(PASTE_END) {
                out.extend_from_slice(&self.held); self.held.clear();
                self.passthrough = false; self.in_paste = false;
            } else if self.held.len() > PASTE_END.len() {
                let split = self.held.len() - (PASTE_END.len() - 1);
                out.extend_from_slice(&self.held[..split]); self.held.drain(..split);
            }
            return false;
        }
        if !self.in_paste {
            if let Some(at) = find(&self.held, PASTE_START) {
                out.extend_from_slice(&self.held[..at]); self.held.drain(..at); self.in_paste = true;
            } else {
                let split = self.held.len() - partial_suffix(&self.held, PASTE_START);
                out.extend_from_slice(&self.held[..split]); self.held.drain(..split);
                return false;
            }
        }
        if let Some(at) = find(&self.held[PASTE_START.len().min(self.held.len())..], PASTE_END) {
            let end = PASTE_START.len() + at;
            let body = self.held[PASTE_START.len()..end].to_vec();
            let suppressed = crate::clipboard::intercept_report_paste(&body);
            if !suppressed { out.extend_from_slice(&self.held[..end + PASTE_END.len()]); }
            self.held.drain(..end + PASTE_END.len()); self.in_paste = false;
            let later = self.process(out);
            return suppressed || later;
        }
        if self.held.len() > MAX_HELD {
            if crate::clipboard::report_prefix_matches(self.held.strip_prefix(PASTE_START).unwrap_or(&self.held)) {
                crate::clipboard::restore_displaced_clipboard();
                let tail = partial_suffix(&self.held, PASTE_END);
                let suffix = self.held[self.held.len() - tail..].to_vec();
                self.held = suffix;
                self.in_paste = false; self.discarding = true;
                return true;
            }
            self.passthrough = true; self.process(out);
        }
        false
    }
}
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}
fn partial_suffix(bytes: &[u8], marker: &[u8]) -> usize {
    (1..marker.len()).rev().find(|&n| bytes.ends_with(&marker[..n])).unwrap_or(0)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fragmented_marker_and_ordinary_text() {
        let mut guard = ReportPasteGuard::new(); let now = Instant::now();
        assert_eq!(guard.feed(b"echo hi\x1b[20", now).0, b"echo hi");
        assert!(guard.feed(b"0~hello", now).0.is_empty());
        assert_eq!(guard.feed(b"\x1b[201~next", now).0, b"\x1b[200~hello\x1b[201~next");
    }
    #[test]
    fn unrelated_paste_is_forwarded_unchanged() {
        let mut guard = ReportPasteGuard::new(); let now = Instant::now();
        let paste = b"\x1b[200~echo ordinary\\n\x1b[201~";
        assert_eq!(guard.feed(paste, now).0, paste);
    }
    #[test]
    fn timeout_releases_unrelated_partial_paste() {
        let mut guard = ReportPasteGuard::new(); let now = Instant::now();
        assert!(guard.feed(b"\x1b[200~ordinary", now).0.is_empty());
        assert_eq!(guard.flush_if_due(now + STALL).0, b"\x1b[200~ordinary");
    }
}
