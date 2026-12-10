use crate::client::ipc::ClipboardResult;
use crate::clipboard::ClipboardBuffer;
use crate::clipboard_ipc::PublicationIntent;
use std::collections::VecDeque;

/// One capture waiting for (or in) publication, with the intent it must be
/// published under.
struct QueuedCapture {
    buffer: ClipboardBuffer,
    intent: PublicationIntent,
}

impl QueuedCapture {
    fn automatic(buffer: ClipboardBuffer) -> Self {
        Self {
            buffer,
            intent: PublicationIntent::Automatic,
        }
    }

    fn explicit(buffer: ClipboardBuffer) -> Self {
        Self {
            buffer,
            intent: PublicationIntent::Explicit,
        }
    }

    /// Whether this capture was placed by a deliberate user action.
    fn explicit_intent(&self) -> bool {
        matches!(self.intent, PublicationIntent::Explicit)
    }

    fn needs_chunking(&self) -> bool {
        crate::clipboard::needs_chunking(&self.buffer)
            || self.buffer.len() > crate::clipboard_ipc::MAX_TRANSFER_SIZE
    }
}

/// Owns the latest capture awaiting native clipboard publication.
///
/// Only one transfer may be in flight. A newer capture replaces an older
/// pending capture, but never mutates the bytes already owned by the IPC
/// client. A failure before the transfer starts restores the pending capture;
/// a server rejection or uncertain disconnect never replays a started write.
#[derive(Default)]
pub(crate) struct ClipboardDispatch {
    pending: Option<QueuedCapture>,
    ordered: VecDeque<QueuedCapture>,
    in_flight: Option<QueuedCapture>,
    pager_pending: Option<QueuedCapture>,
    in_flight_is_pager: bool,
    in_flight_is_ordered: bool,
    chunked_retry_blocked: bool,
}

impl ClipboardDispatch {
    pub(crate) fn queue(&mut self, buffer: ClipboardBuffer) {
        crate::clipboard::remember(&buffer);
        self.pending = Some(QueuedCapture::automatic(buffer));
        self.chunked_retry_blocked = false;
    }

    /// Queue a deliberate user publication (repaste, manual request).
    /// Explicit intent needs no focus evidence: the service admits it under
    /// the explicit-intent policy of the authenticated session. A newer
    /// deliberate action replaces an older one still waiting.
    pub(crate) fn queue_explicit(&mut self, buffer: ClipboardBuffer) {
        crate::clipboard::remember(&buffer);
        self.pending = Some(QueuedCapture::explicit(buffer));
        self.chunked_retry_blocked = false;
    }

    /// Queue a hotkey screen capture. A deliberate global action: published
    /// through the explicit-intent policy, and not remembered — Ctrl+C at an
    /// empty prompt and `cvb repaste` give back the last command output, not a
    /// screenshot taken since.
    pub(crate) fn queue_screenshot(&mut self, buffer: ClipboardBuffer) {
        self.pending = Some(QueuedCapture::explicit(buffer));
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
        self.ordered.push_back(QueuedCapture::automatic(buffer));
        self.chunked_retry_blocked = false;
    }

    /// Take a pending oversized capture for the nonblocking interactive
    /// chunk pager, which now owns key handling in the proxy poll loop.
    pub(crate) fn take_chunked_pending(&mut self) -> Option<(ClipboardBuffer, PublicationIntent)> {
        if self.in_flight.is_some() || self.chunked_retry_blocked {
            return None;
        }
        let oversized = self
            .pending
            .as_ref()
            .is_some_and(|queued| queued.needs_chunking());
        if !oversized {
            return None;
        }
        self.pending
            .take()
            .map(|queued| (queued.buffer, queued.intent))
    }

    /// Whether the pending capture is an oversized deliberate action that
    /// must reach the interactive pager even without focus evidence.
    pub(crate) fn has_chunked_explicit_pending(&self) -> bool {
        self.in_flight.is_none()
            && !self.chunked_retry_blocked
            && self
                .pending
                .as_ref()
                .is_some_and(|queued| queued.explicit_intent() && queued.needs_chunking())
    }

    /// Re-queue a capture under its original intent (a failed pager start).
    pub(crate) fn queue_with_intent(&mut self, buffer: ClipboardBuffer, intent: PublicationIntent) {
        match intent {
            PublicationIntent::Automatic => self.queue(buffer),
            PublicationIntent::Explicit => self.queue_explicit(buffer),
        }
    }

    /// Queue one pager part ahead of ordinary captures. Pager parts are never
    /// coalesced or replaced by a newer capture, and keep the intent of the
    /// capture the pager is publishing.
    pub(crate) fn queue_pager_chunk(&mut self, buffer: ClipboardBuffer, intent: PublicationIntent) {
        debug_assert!(self.pager_pending.is_none());
        self.pager_pending = Some(QueuedCapture { buffer, intent });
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
    /// arrived while the user was navigating it. The original keeps the
    /// intent of the capture the pager was publishing.
    pub(crate) fn retain_failed_pager(
        &mut self,
        buffer: ClipboardBuffer,
        intent: PublicationIntent,
    ) {
        if self.pending.is_none() {
            self.pending = Some(QueuedCapture { buffer, intent });
            self.chunked_retry_blocked = true;
        }
    }

    pub(crate) fn block_chunked_retry(&mut self) {
        self.chunked_retry_blocked = true;
    }

    pub(crate) fn retry_chunked(&mut self) {
        self.chunked_retry_blocked = false;
    }

    /// Move the next eligible publication into the in-flight slot when the
    /// session is registered. An explicit publication needs no focus
    /// evidence; an automatic capture additionally requires confirmed
    /// publication eligibility. Returns the bytes to send and the intent
    /// they must be declared with.
    pub(crate) fn begin(
        &mut self,
        focused: bool,
        registered: bool,
    ) -> Option<(Vec<u8>, PublicationIntent)> {
        if !registered || self.in_flight.is_some() {
            return None;
        }
        if self.chunked_retry_blocked
            && self.pending.as_ref().is_some_and(|queued| queued.needs_chunking())
        {
            return None;
        }

        let eligible =
            |queued: &QueuedCapture| matches!(queued.intent, PublicationIntent::Explicit) || focused;

        let (queued, is_pager, is_ordered) =
            if self.pager_pending.as_ref().is_some_and(eligible) {
                (self.pager_pending.take().expect("checked above"), true, false)
            } else if self.ordered.front().is_some_and(eligible) {
                (
                    self.ordered.pop_front().expect("checked above"),
                    false,
                    true,
                )
            } else if self.pending.as_ref().is_some_and(eligible) {
                (self.pending.take().expect("checked above"), false, false)
            } else {
                return None;
            };

        let QueuedCapture { buffer, intent } = queued;
        let bytes = buffer.as_bytes().to_vec();
        self.in_flight = Some(QueuedCapture { buffer, intent });
        self.in_flight_is_pager = is_pager;
        self.in_flight_is_ordered = is_ordered;
        Some((bytes, intent))
    }

    /// The owner's deferred-output policy: when the focus generation ends,
    /// waiting automatic publications are dropped from the queue — they were
    /// remembered when queued and stay available for explicit repaste, but
    /// are never published automatically on a later focus return. Deliberate
    /// publications are not focus-bound and are retained.
    ///
    /// Returns whether any automatic publication was dropped.
    pub(crate) fn automatic_focus_lost(&mut self) -> bool {
        let mut dropped = false;
        if self
            .pending
            .as_ref()
            .is_some_and(|queued| !queued.explicit_intent())
        {
            self.pending = None;
            dropped = true;
        }
        if self
            .ordered
            .iter()
            .any(|queued| !queued.explicit_intent())
        {
            self.ordered.retain(|queued| queued.explicit_intent());
            dropped = true;
        }
        dropped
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
                let queued = self.in_flight.take().ok_or_else(|| {
                    "clipboard write completed without an in-flight capture".to_string()
                })?;
                crate::clipboard::note_published(&queued.buffer);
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
        let queued = self.in_flight.take();
        if self.in_flight_is_pager {
            self.pager_pending = queued;
        } else if self.in_flight_is_ordered
            && let Some(queued) = queued
        {
            self.ordered.push_front(queued);
        } else if let Some(queued) = queued
            && self.pending.is_none()
        {
            self.pending = Some(queued);
        }
        self.in_flight_is_pager = false;
        self.in_flight_is_ordered = false;
    }

    #[cfg(test)]
    fn pending_bytes(&self) -> Option<&[u8]> {
        self.pending.as_ref().map(|queued| queued.buffer.as_bytes())
    }

    #[cfg(test)]
    fn in_flight_bytes(&self) -> Option<&[u8]> {
        self.in_flight
            .as_ref()
            .map(|queued| queued.buffer.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::ClipboardDispatch;
    use crate::client::ipc::ClipboardResult;
    use crate::clipboard::ClipboardBuffer;
    use crate::clipboard_ipc::PublicationIntent;

    fn buffer(bytes: &[u8]) -> ClipboardBuffer {
        ClipboardBuffer::new(bytes.to_vec())
    }

    fn automatic(bytes: &[u8]) -> Option<(Vec<u8>, PublicationIntent)> {
        Some((bytes.to_vec(), PublicationIntent::Automatic))
    }

    #[test]
    fn begin_waits_for_focus_and_registration() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue(buffer(b"capture"));

        assert!(dispatch.begin(false, true).is_none());
        assert!(dispatch.begin(true, false).is_none());
        assert_eq!(dispatch.pending_bytes(), Some(b"capture".as_slice()));
        assert_eq!(dispatch.begin(true, true), automatic(b"capture"));
        assert!(dispatch.pending_bytes().is_none());
        assert_eq!(dispatch.in_flight_bytes(), Some(b"capture".as_slice()));
    }

    #[test]
    fn explicit_publication_needs_no_focus_evidence() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue_explicit(buffer(b"deliberate"));

        assert_eq!(
            dispatch.begin(false, true),
            Some((b"deliberate".to_vec(), PublicationIntent::Explicit))
        );
        // Registration is still required: the service must know the session.
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue_explicit(buffer(b"deliberate"));
        assert!(dispatch.begin(false, false).is_none());
    }

    #[test]
    fn a_newer_deliberate_action_replaces_an_older_waiting_one() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue_explicit(buffer(b"first request"));
        dispatch.queue_explicit(buffer(b"second request"));

        assert_eq!(
            dispatch.begin(true, true),
            Some((b"second request".to_vec(), PublicationIntent::Explicit))
        );
    }

    #[test]
    fn focus_loss_drops_waiting_automatic_publications_but_not_explicit_ones() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue(buffer(b"automatic"));
        dispatch.queue_ordered(buffer(b"ordered report"));
        dispatch.queue_explicit(buffer(b"deliberate"));

        assert!(dispatch.automatic_focus_lost());
        assert_eq!(dispatch.pending_bytes(), Some(b"deliberate".as_slice()));
        assert!(!dispatch.has_ordered_pending());

        // The retained deliberate action still publishes without focus.
        assert_eq!(
            dispatch.begin(false, true),
            Some((b"deliberate".to_vec(), PublicationIntent::Explicit))
        );
    }

    #[test]
    fn focus_loss_without_waiting_publications_reports_nothing_dropped() {
        let mut dispatch = ClipboardDispatch::default();
        assert!(!dispatch.automatic_focus_lost());

        dispatch.queue_explicit(buffer(b"deliberate"));
        assert!(!dispatch.automatic_focus_lost());
        assert_eq!(dispatch.pending_bytes(), Some(b"deliberate".as_slice()));
    }

    #[test]
    fn only_one_transfer_can_be_in_flight() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue(buffer(b"first"));

        assert_eq!(dispatch.begin(true, true), automatic(b"first"));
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
        assert_eq!(dispatch.begin(true, true), automatic(b"second"));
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
        dispatch.queue_pager_chunk(buffer(b"pager part"), PublicationIntent::Automatic);

        assert_eq!(dispatch.begin(true, true), automatic(b"pager part"));
        assert!(dispatch.in_flight_is_pager());
        assert_eq!(dispatch.pending_bytes(), Some(b"newer capture".as_slice()));

        dispatch.complete(Ok(ClipboardResult::Write)).unwrap();
        assert!(!dispatch.in_flight_is_pager());
        assert_eq!(dispatch.begin(true, true), automatic(b"newer capture"));
    }

    #[test]
    fn explicit_pager_parts_publish_while_an_automatic_pager_part_waits_for_focus() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue_pager_chunk(buffer(b"repaste part"), PublicationIntent::Explicit);

        assert_eq!(
            dispatch.begin(false, true),
            Some((b"repaste part".to_vec(), PublicationIntent::Explicit))
        );

        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue_pager_chunk(buffer(b"capture part"), PublicationIntent::Automatic);
        assert!(dispatch.begin(false, true).is_none());
        assert!(dispatch.has_pager_pending());
    }

    #[test]
    fn failed_pager_transfer_restores_only_the_pager_part() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue_pager_chunk(buffer(b"part"), PublicationIntent::Automatic);
        assert_eq!(dispatch.begin(true, true), automatic(b"part"));

        dispatch.transfer_failed();

        assert!(dispatch.has_pager_pending());
        assert_eq!(dispatch.begin(true, true), automatic(b"part"));
        assert!(dispatch.in_flight_is_pager());
    }

    #[test]
    fn disconnect_discards_uncertain_pager_part_but_keeps_newer_capture() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue_pager_chunk(buffer(b"uncertain part"), PublicationIntent::Automatic);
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
        dispatch.retain_failed_pager(buffer(b"original oversized capture"), PublicationIntent::Automatic);

        assert_eq!(dispatch.pending_bytes(), Some(b"newer".as_slice()));
        assert_eq!(dispatch.begin(true, true), automatic(b"newer"));
    }

    #[test]
    fn failed_pager_retains_original_only_when_no_newer_capture_exists() {
        let mut dispatch = ClipboardDispatch::default();
        let oversized = buffer(&vec![b'x'; crate::clipboard_ipc::MAX_TRANSFER_SIZE + 1]);
        dispatch.retain_failed_pager(oversized, PublicationIntent::Automatic);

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

        assert_eq!(dispatch.begin(true, true), automatic(b"failure report"));
        dispatch.complete(Ok(ClipboardResult::Write)).unwrap();
        assert_eq!(dispatch.begin(true, true), automatic(b"review bundle"));
        dispatch.complete(Ok(ClipboardResult::Write)).unwrap();
        assert_eq!(
            dispatch.begin(true, true),
            automatic(b"newer terminal capture")
        );
    }

    #[test]
    fn failed_ordered_write_is_restored_ahead_of_later_publications() {
        let mut dispatch = ClipboardDispatch::default();
        dispatch.queue_ordered(buffer(b"first report"));
        dispatch.queue_ordered(buffer(b"second report"));

        assert_eq!(dispatch.begin(true, true), automatic(b"first report"));
        dispatch.transfer_failed();
        assert_eq!(dispatch.begin(true, true), automatic(b"first report"));
        dispatch.complete(Ok(ClipboardResult::Write)).unwrap();
        assert_eq!(dispatch.begin(true, true), automatic(b"second report"));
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
        // A deliberate global action: explicit intent, no focus needed.
        assert_eq!(
            dispatch.begin(false, true),
            Some((screenshot.into_bytes(), PublicationIntent::Explicit))
        );
    }
}
