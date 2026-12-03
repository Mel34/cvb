use crate::client::ipc::ClipboardResult;
use crate::clipboard::ClipboardBuffer;
use std::collections::VecDeque;

/// Owns the latest capture awaiting native clipboard publication.
///
/// Only one transfer may be in flight. A newer capture replaces an older
/// pending capture, but never mutates the bytes already owned by the IPC
/// client. A failure before the transfer starts restores the pending capture;
/// a server rejection or uncertain disconnect never replays a started write.
#[derive(Default)]
pub(crate) struct ClipboardDispatch {
    pending: Option<ClipboardBuffer>,
    ordered: VecDeque<ClipboardBuffer>,
    in_flight: Option<ClipboardBuffer>,
    pager_pending: Option<ClipboardBuffer>,
    in_flight_is_pager: bool,
    in_flight_is_ordered: bool,
    chunked_retry_blocked: bool,
}

impl ClipboardDispatch {
    pub(crate) fn queue(&mut self, buffer: ClipboardBuffer) {
        crate::clipboard::remember(&buffer);
        self.pending = Some(buffer);
        self.chunked_retry_blocked = false;
    }

    /// Queue a hotkey screen capture. It is published like any capture but is
    /// not remembered: Ctrl+C at an empty prompt and `cvb repaste` give back
    /// the last command output, not a screenshot taken since.
    pub(crate) fn queue_screenshot(&mut self, buffer: ClipboardBuffer) {
        self.pending = Some(buffer);
        self.chunked_retry_blocked = false;
    }

    /// Queue a publication that must follow earlier reports in order. Ordinary
    /// captures still coalesce in the pending slot; this lane is for deliberate
    /// multi-stage interactions such as a failure report followed by a picker bundle.
    pub(crate) fn queue_ordered(&mut self, buffer: ClipboardBuffer) {
        crate::clipboard::remember(&buffer);
        if let Some(pending) = self.pending.take() {
            self.ordered.push_back(pending);
        }
        self.ordered.push_back(buffer);
        self.chunked_retry_blocked = false;
    }

    /// Take a pending oversized capture for the nonblocking interactive
    /// chunk pager, which now owns key handling in the proxy poll loop.
    pub(crate) fn take_chunked_pending(&mut self) -> Option<ClipboardBuffer> {
        if self.in_flight.is_some() || self.chunked_retry_blocked {
            return None;
        }
        let oversized = self.pending.as_ref().is_some_and(|buffer| {
            crate::clipboard::needs_chunking(buffer)
                || buffer.len() > crate::clipboard_ipc::MAX_TRANSFER_SIZE
        });
        if !oversized {
            return None;
        }
        self.pending.take()
    }

    /// Queue one pager part ahead of ordinary captures. Pager parts are never
    /// coalesced or replaced by a newer capture.
    pub(crate) fn queue_pager_chunk(&mut self, buffer: ClipboardBuffer) {
        debug_assert!(self.pager_pending.is_none());
        self.pager_pending = Some(buffer);
    }

    /// A capture or ordered report is waiting for publication.
    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some() || !self.ordered.is_empty()
    }

    pub(crate) fn has_pager_pending(&self) -> bool {
        self.pager_pending.is_some()
    }

    pub(crate) fn in_flight_is_pager(&self) -> bool {
        self.in_flight_is_pager
    }

    pub(crate) fn in_flight_is_ordered(&self) -> bool {
        self.in_flight_is_ordered
    }

    pub(crate) fn has_ordered_pending(&self) -> bool {
        !self.ordered.is_empty()
    }

    /// Retain a failed pager's original capture only when no newer capture
    /// arrived while the user was navigating it.
    pub(crate) fn retain_failed_pager(&mut self, buffer: ClipboardBuffer) {
        if self.pending.is_none() {
            self.pending = Some(buffer);
            self.chunked_retry_blocked = true;
        }
    }

    pub(crate) fn block_chunked_retry(&mut self) {
        self.chunked_retry_blocked = true;
    }

    pub(crate) fn retry_chunked(&mut self) {
        self.chunked_retry_blocked = false;
    }

    /// Move the latest pending capture into the in-flight slot when the
    /// session is registered and the terminal is eligible to publish.
    /// Returns a separate byte vector for SessionClient ownership.
    pub(crate) fn begin(&mut self, focused: bool, registered: bool) -> Option<Vec<u8>> {
        if !focused || !registered || self.in_flight.is_some() {
            return None;
        }
        if self.chunked_retry_blocked
            && self.pending.as_ref().is_some_and(|buffer| {
                crate::clipboard::needs_chunking(buffer)
                    || buffer.len() > crate::clipboard_ipc::MAX_TRANSFER_SIZE
            })
        {
            return None;
        }

        let (buffer, is_pager, is_ordered) = if let Some(buffer) = self.pager_pending.take() {
            (buffer, true, false)
        } else if let Some(buffer) = self.ordered.pop_front() {
            (buffer, false, true)
        } else {
            (self.pending.take()?, false, false)
        };
        let bytes = buffer.as_bytes().to_vec();
        self.in_flight = Some(buffer);
        self.in_flight_is_pager = is_pager;
        self.in_flight_is_ordered = is_ordered;
        Some(bytes)
    }

    /// Complete the one active transfer. Only an acknowledged write is
    /// considered published. A response error is terminal for that attempt:
    /// do not replay a write after the service has rejected it.
    pub(crate) fn complete(
        &mut self,
        result: Result<ClipboardResult, String>,
    ) -> Result<(), String> {
        match result {
            Ok(ClipboardResult::Write) => {
                self.in_flight_is_pager = false;
                self.in_flight_is_ordered = false;
                let buffer = self.in_flight.take().ok_or_else(|| {
                    "clipboard write completed without an in-flight capture".to_string()
                })?;
                crate::clipboard::note_published(&buffer);
                Ok(())
            }
            Ok(ClipboardResult::Read(_)) | Ok(ClipboardResult::Restore) => {
                self.in_flight = None;
                self.in_flight_is_pager = false;
                self.in_flight_is_ordered = false;
                Err("unexpected clipboard read result in capture dispatch".into())
            }
            Err(error) => {
                self.in_flight = None;
                self.in_flight_is_pager = false;
                self.in_flight_is_ordered = false;
                Err(error)
            }
        }
    }

    /// Restore an attempt rejected before the IPC transfer could begin.
    pub(crate) fn transfer_failed(&mut self) {
        self.restore_in_flight();
    }

    /// A disconnect leaves publication outcome uncertain. Do not replay that
    /// write automatically; the session-local saved buffer remains available
    /// for an explicit repaste. A newer capture queued during the transfer is
    /// independent and remains eligible for publication.
    pub(crate) fn disconnected(&mut self) {
        self.in_flight = None;
        self.in_flight_is_pager = false;
        self.in_flight_is_ordered = false;
        // A pager's current part may have reached the compositor before the
        // connection was lost. Never replay that uncertain publication.
        self.pager_pending = None;
    }

    fn restore_in_flight(&mut self) {
        let buffer = self.in_flight.take();
        if self.in_flight_is_pager {
            self.pager_pending = buffer;
        } else if self.in_flight_is_ordered {
            if let Some(buffer) = buffer {
                self.ordered.push_front(buffer);
            }
        } else if let Some(buffer) = buffer
            && self.pending.is_none()
        {
            self.pending = Some(buffer);
        }
        self.in_flight_is_pager = false;
        self.in_flight_is_ordered = false;
    }

    #[cfg(test)]
    fn pending_bytes(&self) -> Option<&[u8]> {
        self.pending.as_ref().map(ClipboardBuffer::as_bytes)
    }

    #[cfg(test)]
    fn in_flight_bytes(&self) -> Option<&[u8]> {
        self.in_flight.as_ref().map(ClipboardBuffer::as_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::ClipboardDispatch;
    use crate::client::ipc::ClipboardResult;
    use crate::clipboard::ClipboardBuffer;

    fn buffer(bytes: &[u8]) -> ClipboardBuffer {
        ClipboardBuffer::new(bytes.to_vec())
    }

    #[test]
    fn begin_waits_for_focus_and_registration() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue(buffer(b"capture"));

        assert!(dispatch.begin(false, true).is_none());
        assert!(dispatch.begin(true, false).is_none());
        assert_eq!(dispatch.pending_bytes(), Some(b"capture".as_slice()));
        assert_eq!(dispatch.begin(true, true), Some(b"capture".to_vec()));
        assert!(dispatch.pending_bytes().is_none());
        assert_eq!(dispatch.in_flight_bytes(), Some(b"capture".as_slice()));
    }

    #[test]
    fn only_one_transfer_can_be_in_flight() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue(buffer(b"first"));

        assert_eq!(dispatch.begin(true, true), Some(b"first".to_vec()));
        dispatch.queue(buffer(b"second"));

        assert!(dispatch.begin(true, true).is_none());
        assert_eq!(dispatch.in_flight_bytes(), Some(b"first".as_slice()));
        assert_eq!(dispatch.pending_bytes(), Some(b"second".as_slice()));
    }

    #[test]
    fn newer_capture_survives_acknowledgement_of_older_transfer() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue(buffer(b"first"));
        dispatch.begin(true, true).unwrap();
        dispatch.queue(buffer(b"second"));

        dispatch.complete(Ok(ClipboardResult::Write)).unwrap();

        assert!(dispatch.in_flight_bytes().is_none());
        assert_eq!(dispatch.pending_bytes(), Some(b"second".as_slice()));
        assert_eq!(dispatch.begin(true, true), Some(b"second".to_vec()));
    }

    #[test]
    fn server_rejection_does_not_automatically_replay_the_capture() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue(buffer(b"retry"));
        dispatch.begin(true, true).unwrap();

        assert_eq!(
            dispatch.complete(Err("service unavailable".into())),
            Err("service unavailable".into())
        );
        assert!(dispatch.pending_bytes().is_none());
        assert!(dispatch.in_flight_bytes().is_none());
    }

    #[test]
    fn failed_old_transfer_does_not_replace_newer_pending_capture() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue(buffer(b"old"));
        dispatch.begin(true, true).unwrap();
        dispatch.queue(buffer(b"new"));

        dispatch.transfer_failed();

        assert_eq!(dispatch.pending_bytes(), Some(b"new".as_slice()));
        assert!(dispatch.in_flight_bytes().is_none());
    }

    #[test]
    fn disconnect_does_not_replay_an_uncertain_write() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue(buffer(b"uncertain"));
        dispatch.begin(true, true).unwrap();

        dispatch.disconnected();

        assert!(dispatch.pending_bytes().is_none());
        assert!(dispatch.in_flight_bytes().is_none());
    }

    #[test]
    fn disconnect_preserves_a_newer_capture_queued_during_the_write() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue(buffer(b"uncertain"));
        dispatch.begin(true, true).unwrap();
        dispatch.queue(buffer(b"newer"));

        dispatch.disconnected();

        assert_eq!(dispatch.pending_bytes(), Some(b"newer".as_slice()));
        assert!(dispatch.in_flight_bytes().is_none());
    }

    #[test]
    fn successful_completion_without_in_flight_transfer_is_rejected() {
        let mut dispatch = ClipboardDispatch::default();
        assert!(dispatch.complete(Ok(ClipboardResult::Write)).is_err());
    }

    #[test]
    fn unexpected_read_result_discards_the_in_flight_attempt() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue(buffer(b"capture"));
        dispatch.begin(true, true).unwrap();

        assert!(dispatch.complete(Ok(ClipboardResult::Read(None))).is_err());
        assert!(dispatch.pending_bytes().is_none());
    }

    #[test]
    fn pager_chunk_is_prioritized_without_replacing_newer_capture() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue(buffer(b"newer capture"));
        dispatch.queue_pager_chunk(buffer(b"pager part"));

        assert_eq!(dispatch.begin(true, true), Some(b"pager part".to_vec()));
        assert!(dispatch.in_flight_is_pager());
        assert_eq!(dispatch.pending_bytes(), Some(b"newer capture".as_slice()));

        dispatch.complete(Ok(ClipboardResult::Write)).unwrap();
        assert!(!dispatch.in_flight_is_pager());
        assert_eq!(dispatch.begin(true, true), Some(b"newer capture".to_vec()));
    }

    #[test]
    fn failed_pager_transfer_restores_only_the_pager_part() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue_pager_chunk(buffer(b"part"));
        assert_eq!(dispatch.begin(true, true), Some(b"part".to_vec()));

        dispatch.transfer_failed();

        assert!(dispatch.has_pager_pending());
        assert_eq!(dispatch.begin(true, true), Some(b"part".to_vec()));
        assert!(dispatch.in_flight_is_pager());
    }

    #[test]
    fn disconnect_discards_uncertain_pager_part_but_keeps_newer_capture() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue_pager_chunk(buffer(b"uncertain part"));
        dispatch.begin(true, true).unwrap();
        dispatch.queue(buffer(b"newer capture"));

        dispatch.disconnected();

        assert!(!dispatch.has_pager_pending());
        assert!(dispatch.in_flight_bytes().is_none());
        assert_eq!(dispatch.pending_bytes(), Some(b"newer capture".as_slice()));
    }

    #[test]
    fn failed_pager_does_not_replace_a_newer_pending_capture() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue(buffer(b"newer"));
        dispatch.retain_failed_pager(buffer(b"original oversized capture"));

        assert_eq!(dispatch.pending_bytes(), Some(b"newer".as_slice()));
        assert_eq!(dispatch.begin(true, true), Some(b"newer".to_vec()));
    }

    #[test]
    fn failed_pager_retains_original_only_when_no_newer_capture_exists() {
        let mut dispatch = ClipboardDispatch::default();
        let oversized = buffer(&vec![b'x'; crate::clipboard_ipc::MAX_TRANSFER_SIZE + 1]);
        dispatch.retain_failed_pager(oversized);

        assert!(dispatch.begin(true, true).is_none());
        dispatch.retry_chunked();
        assert!(dispatch.begin(true, true).is_some());
    }

    #[test]
    fn blocked_chunked_capture_waits_for_explicit_retry() {
        let mut dispatch = ClipboardDispatch::default();
        let oversized = buffer(&vec![b'x'; crate::clipboard_ipc::MAX_TRANSFER_SIZE + 1]);
        dispatch.queue(oversized);
        dispatch.block_chunked_retry();

        assert!(dispatch.begin(true, true).is_none());

        dispatch.retry_chunked();
        assert!(dispatch.begin(true, true).is_some());
    }

    #[test]
    fn ordered_reports_publish_before_the_latest_ordinary_capture() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue(buffer(b"failure report"));
        dispatch.queue_ordered(buffer(b"review bundle"));
        dispatch.queue(buffer(b"newer terminal capture"));

        assert_eq!(dispatch.begin(true, true), Some(b"failure report".to_vec()));
        dispatch.complete(Ok(ClipboardResult::Write)).unwrap();
        assert_eq!(dispatch.begin(true, true), Some(b"review bundle".to_vec()));
        dispatch.complete(Ok(ClipboardResult::Write)).unwrap();
        assert_eq!(
            dispatch.begin(true, true),
            Some(b"newer terminal capture".to_vec())
        );
    }

    #[test]
    fn failed_ordered_write_is_restored_ahead_of_later_publications() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue_ordered(buffer(b"first report"));
        dispatch.queue_ordered(buffer(b"second report"));

        assert_eq!(dispatch.begin(true, true), Some(b"first report".to_vec()));
        dispatch.transfer_failed();
        assert_eq!(dispatch.begin(true, true), Some(b"first report".to_vec()));
        dispatch.complete(Ok(ClipboardResult::Write)).unwrap();
        assert_eq!(dispatch.begin(true, true), Some(b"second report".to_vec()));
    }

    #[test]
    fn queue_replaces_older_pending_capture() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue(buffer(b"first"));
        dispatch.queue(buffer(b"latest"));

        assert_eq!(dispatch.pending_bytes(), Some(b"latest".as_slice()));
    }

    #[test]
    fn screenshots_are_published_but_not_remembered_for_repaste() {
        // Bytes no other test produces, so a parallel test cannot fake a pass
        // or a failure through the shared saved buffer.
        let screenshot = format!(
            "screenshot-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        );
        let mut dispatch = ClipboardDispatch::default();

        dispatch.queue_screenshot(ClipboardBuffer::new(screenshot.clone().into_bytes()));

        assert_ne!(
            crate::clipboard::last_copy().map(|last| last.as_bytes().to_vec()),
            Some(screenshot.clone().into_bytes())
        );
        assert_eq!(dispatch.begin(true, true), Some(screenshot.into_bytes()));
    }
}
