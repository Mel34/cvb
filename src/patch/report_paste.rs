//! Holds bracketed pastes until a complete CVB report can be excluded.
use super::paste::{PASTE_END, PASTE_START};
use std::time::{Duration, Instant};
const MAX_HELD: usize = 16 * 1024 * 1024;
const STALL: Duration = Duration::from_secs(30);
const PARTIAL_MARKER_WAIT: Duration = Duration::from_millis(30);

#[derive(Debug, Default)]
pub(crate) struct ReportPasteGuard {
    held: Vec<u8>,
    in_paste: bool,
    passthrough: bool,
    discarding: bool,
    deadline: Option<Instant>,
}
impl ReportPasteGuard {
    pub(crate) fn new() -> Self {
        Self::default()
    }
    pub(crate) fn poll_timeout_ms(&self, now: Instant) -> Option<u16> {
        let left = self.deadline?.saturating_duration_since(now);
        let ms = left.as_millis() + u128::from(left.subsec_nanos() % 1_000_000 != 0);
        Some(ms.max(1).min(u128::from(u16::MAX)) as u16)
    }
    pub(crate) fn feed(&mut self, bytes: &[u8], now: Instant) -> (Vec<u8>, bool) {
        let mut out = Vec::new();
        self.held.extend_from_slice(bytes);
        let suppressed = self.process(&mut out);
        self.deadline = if self.held.is_empty() {
            None
        } else if self.in_paste || self.discarding || self.passthrough {
            Some(now + STALL)
        } else {
            Some(now + PARTIAL_MARKER_WAIT)
        };
        (out, suppressed)
    }
    pub(crate) fn flush_if_due(&mut self, now: Instant) -> (Vec<u8>, bool) {
        if !self.deadline.is_some_and(|deadline| now >= deadline) {
            return (Vec::new(), false);
        }
        self.deadline = None;
        if self.in_paste
            && suppress_incomplete_report(
                self.held.strip_prefix(PASTE_START).unwrap_or(&self.held),
            )
        {
            let tail = partial_suffix(&self.held, PASTE_END);
            let suffix = self.held[self.held.len() - tail..].to_vec();
            self.held = suffix;
            self.in_paste = false;
            self.passthrough = false;
            self.discarding = true;
            return (Vec::new(), true);
        }
        let bytes = std::mem::take(&mut self.held);
        if self.in_paste {
            self.passthrough = true;
        }
        (bytes, false)
    }
    fn process(&mut self, out: &mut Vec<u8>) -> bool {
        let mut suppressed_any = false;
        loop {
            if self.discarding {
                if let Some(end) = find(&self.held, PASTE_END) {
                    self.held.drain(..end + PASTE_END.len());
                    self.discarding = false;
                    continue;
                }
                let keep = partial_suffix(&self.held, PASTE_END);
                let split = self.held.len() - keep;
                self.held.drain(..split);
                return suppressed_any;
            }
            if self.passthrough {
                if let Some(end) = find(&self.held, PASTE_END) {
                    let finish = end + PASTE_END.len();
                    out.extend_from_slice(&self.held[..finish]);
                    self.held.drain(..finish);
                    self.passthrough = false;
                    self.in_paste = false;
                    continue;
                }
                let keep = partial_suffix(&self.held, PASTE_END);
                let split = self.held.len() - keep;
                out.extend_from_slice(&self.held[..split]);
                self.held.drain(..split);
                return suppressed_any;
            }
            if !self.in_paste {
                if let Some(at) = find(&self.held, PASTE_START) {
                    out.extend_from_slice(&self.held[..at]);
                    self.held.drain(..at);
                    self.in_paste = true;
                } else {
                    let keep = partial_suffix(&self.held, PASTE_START);
                    let split = self.held.len() - keep;
                    out.extend_from_slice(&self.held[..split]);
                    self.held.drain(..split);
                    return suppressed_any;
                }
            }
            // Only hold bytes that could still be CVB's own published report.
            // As soon as an in-progress bracketed paste diverges from that
            // report, stream it to the patch recognizer. That recognizer has
            // separate short/long deadlines for patch and ordinary pastes.
            // Holding every unrelated paste here for STALL masked those
            // deadlines and made a stalled patch look complete when its end
            // marker eventually arrived.
            let body_start = PASTE_START.len().min(self.held.len());
            if find(&self.held[body_start..], PASTE_END).is_none() {
                let body = &self.held[body_start..];
                if looks_like_patch_prefix(body)
                    && !crate::clipboard::report_prefix_matches(body)
                    && !looks_like_command_block_report(body)
                {
                    self.passthrough = true;
                    continue;
                }
            }
            if let Some(at) = find(
                &self.held[PASTE_START.len().min(self.held.len())..],
                PASTE_END,
            ) {
                let end = PASTE_START.len() + at;
                let body = self.held[PASTE_START.len()..end].to_vec();
                // A report may be pasted after a newer capture replaced the saved
                // report, or its presentation may have changed in transit.
                // Never execute a recognizable CVB report as shell input.
                // Only an exact owned-report match requests restoration.
                let suppressed = crate::clipboard::intercept_report_paste(&body)
                    || looks_like_command_block_report(&body);
                if !suppressed {
                    out.extend_from_slice(&self.held[..end + PASTE_END.len()]);
                }
                self.held.drain(..end + PASTE_END.len());
                self.in_paste = false;
                suppressed_any |= suppressed;
                continue;
            }
            if self.held.len() > MAX_HELD {
                if suppress_incomplete_report(
                    self.held.strip_prefix(PASTE_START).unwrap_or(&self.held),
                ) {
                    let keep = partial_suffix(&self.held, PASTE_END);
                    let suffix = self.held[self.held.len() - keep..].to_vec();
                    self.held = suffix;
                    self.in_paste = false;
                    self.discarding = true;
                    suppressed_any = true;
                    continue;
                }
                self.passthrough = true;
                continue;
            }
            return suppressed_any;
        }
    }
}
/// Recognize the envelope, not its exact bytes. A terminal or chat client may
/// add a prompt prefix, change line endings or escape Markdown. These changes
/// must not turn CVB's own execution report into executable shell input.
///
/// Only the first nonblank line is considered, so a legitimate command that
/// prints this heading later in its source is not mistaken for a report.
pub(crate) fn looks_like_command_block_report(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body);
    let Some(first) = text
        .split(['\r', '\n'])
        .find(|line| !line.trim().is_empty())
    else {
        return false;
    };
    let first = first.trim();
    let first = first.rsplit_once('▶').map_or(first, |(_, line)| line.trim());
    first.trim_end_matches('\\').trim() == "Command block results:"
}

/// An incomplete paste must not become shell input merely because its closing
/// bracketed-paste marker was delayed or lost. Restore only a known owned
/// report; other report-shaped text is discarded without clipboard mutation.
fn suppress_incomplete_report(body: &[u8]) -> bool {
    if crate::clipboard::report_prefix_matches(body) {
        crate::clipboard::restore_displaced_clipboard();
        true
    } else {
        looks_like_command_block_report(body)
    }
}

fn looks_like_patch_prefix(body: &[u8]) -> bool {
    let body = body.trim_ascii_start();
    body.windows(b"*** Begin Patch".len())
        .any(|window| window == b"*** Begin Patch")
        || body.starts_with(b"diff --git ")
        || (body.starts_with(b"--- ")
            && body.windows(b"+++ ".len()).any(|window| window == b"+++ "))
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
fn partial_suffix(bytes: &[u8], marker: &[u8]) -> usize {
    (1..marker.len())
        .rev()
        .find(|&n| bytes.ends_with(&marker[..n]))
        .unwrap_or(0)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fragmented_marker_and_ordinary_text() {
        let mut guard = ReportPasteGuard::new();
        let now = Instant::now();
        assert_eq!(guard.feed(b"echo hi\x1b[20", now).0, b"echo hi");
        assert!(guard.feed(b"0~hello", now).0.is_empty());
        assert_eq!(
            guard.feed(b"\x1b[201~next", now).0,
            b"\x1b[200~hello\x1b[201~next"
        );
    }
    #[test]
    fn ordinary_partial_paste_stays_buffered_until_timeout() {
        let mut guard = ReportPasteGuard::new();
        let now = Instant::now();
        assert!(guard.feed(b"\x1b[200~ordinary", now).0.is_empty());
        assert_eq!(guard.flush_if_due(now + STALL).0, b"\x1b[200~ordinary");
    }

    #[test]
    fn partial_patch_paste_streams_to_the_patch_recognizer() {
        let mut guard = ReportPasteGuard::new();
        let now = Instant::now();
        let head = b"\x1b[200~*** Begin Patch\n*** Delete File: stalled.txt\n";
        assert_eq!(guard.feed(head, now).0, head);
    }

    #[test]
    fn unrelated_paste_is_forwarded_unchanged() {
        let mut guard = ReportPasteGuard::new();
        let now = Instant::now();
        let paste = b"\x1b[200~echo ordinary\n\x1b[201~";
        assert_eq!(guard.feed(paste, now).0, paste);
    }

    #[test]
    fn unrelated_partial_paste_streams_to_the_patch_recognizer() {
        let mut guard = ReportPasteGuard::new();
        let now = Instant::now();
        let head = b"\x1b[200~*** Begin Patch\n*** Delete File: stalled.txt\n";
        assert_eq!(guard.feed(head, now).0, head);
        assert_eq!(guard.feed(b"\x1b[201~", now).0, b"\x1b[201~");
    }
    #[test]
    fn stale_or_reformatted_command_report_never_reaches_shell() {
        let now = Instant::now();
        let mut guard = ReportPasteGuard::new();
        let pasted = b"\x1b[200~Command block results:\r\rCommand 1/2: git push origin --delete old\rTerminal output:\r  - [deleted] old\rExit status: 0 (PASS)\r\x1b[201~";
        assert_eq!(guard.feed(pasted, now), (Vec::new(), true));

        // Terminal prompt copied along with the report, with a Markdown
        // escape at the end of its heading.
        let mut guard = ReportPasteGuard::new();
        let pasted = "● ~/Projects/rediwm ▶ Command block results:\\\nCommand 1/2: git fetch origin\nExit status: 0 (PASS)\n";
        let mut wrapped = b"\x1b[200~".to_vec();
        wrapped.extend_from_slice(pasted.as_bytes());
        wrapped.extend_from_slice(b"\x1b[201~");
        assert_eq!(guard.feed(&wrapped, now), (Vec::new(), true));
    }

    #[test]
    fn fragmented_report_is_suppressed_on_completion_or_timeout() {
        let now = Instant::now();
        let header = b"\x1b[200~Command block results:\rCommand 1/2: echo hello\r";
        let mut guard = ReportPasteGuard::new();
        assert_eq!(guard.feed(header, now), (Vec::new(), false));
        assert_eq!(
            guard.feed(b"Exit status: 0 (PASS)\r\x1b[201~", now),
            (Vec::new(), true)
        );

        let mut guard = ReportPasteGuard::new();
        assert_eq!(guard.feed(header, now), (Vec::new(), false));
        assert_eq!(guard.flush_if_due(now + STALL), (Vec::new(), true));
        assert_eq!(guard.feed(b"\x1b[201~", now + STALL), (Vec::new(), false));
    }

    #[test]
    fn report_containing_patch_text_does_not_bypass_report_guard() {
        let now = Instant::now();
        let mut guard = ReportPasteGuard::new();
        let start = b"\\x1b[200~Command block results:\\nCommand 1/1: cat example.patch\\n*** Begin Patch\\n";
        assert_eq!(guard.feed(start, now), (Vec::new(), false));
        assert_eq!(
            guard.feed(b"*** End Patch\\nExit status: 0 (PASS)\\n\\x1b[201~", now),
            (Vec::new(), true)
        );
    }

    #[test]
    fn commands_that_only_mention_a_report_are_not_suppressed() {
        let now = Instant::now();
        let mut guard = ReportPasteGuard::new();
        let pasted = b"\x1b[200~printf 'Command block results:\\n'\r\x1b[201~";
        assert_eq!(guard.feed(pasted, now), (pasted.to_vec(), false));
    }

    #[test]
    fn timeout_releases_unrelated_partial_paste() {
        let mut guard = ReportPasteGuard::new();
        let now = Instant::now();
        assert!(guard.feed(b"\x1b[200~ordinary", now).0.is_empty());
        assert_eq!(guard.flush_if_due(now + STALL).0, b"\x1b[200~ordinary");
    }
}
