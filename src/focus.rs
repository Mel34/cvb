//! Which resident session answers the screen-capture hotkey.
//!
//! Every session reads the keyboard through libinput, so one key press reaches
//! all sessions at once. Each would copy its own screen and the last clipboard
//! write would win, whatever window the user meant. This module makes exactly
//! one session answer: the one whose terminal window had the focus most
//! recently.
//!
//! * Each session asks its terminal for focus reports (DECSET 1004). The
//!   terminal then sends `ESC [ I` when its window gains focus and `ESC [ O`
//!   when it loses it. The proxy strips these reports from the input before the
//!   shell or the patch logic sees them.
//! * Each session publishes its focus state in a small file of its own in
//!   `$XDG_RUNTIME_DIR/cvb/focus/`, using the system-wide monotonic clock, so
//!   sessions can be compared without talking to each other.
//! * On a hotkey press every session reads the files of the live sessions and
//!   applies [`answers_hotkey`]: the focused session answers; when no terminal
//!   has the focus (the user is in the browser), the session that was focused
//!   last answers. Nobody else does.
//!
//! A session that cannot read or write the registry answers anyway, so a
//! problem here never loses a capture. `CVB_FOCUS=off` turns the selection off
//! and brings back the old behaviour (every session answers).

use std::fs;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Asks the terminal to report focus changes.
pub const ENABLE: &[u8] = b"\x1b[?1004h";
/// Stops focus reports.
pub const DISABLE: &[u8] = b"\x1b[?1004l";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusEvent {
    In,
    Out,
}

/// Incrementally removes focus reports (`ESC [ I`, `ESC [ O`) from
/// terminal input. A possible report prefix at the end of a read is held until
/// the next read, so terminal read boundaries cannot turn a focus event into
/// ordinary keyboard input.
///
/// Match the paste recognizer's short partial-marker wait so a standalone
/// Escape key is not held indefinitely while we distinguish it from a report.
const PARTIAL_REPORT_WAIT: Duration = Duration::from_millis(30);

#[derive(Default)]
pub struct ReportParser {
    pending: Vec<u8>,
    deadline: Option<Instant>,
}

impl ReportParser {
    pub fn feed(&mut self, input: &[u8], now: Instant) -> (Vec<u8>, Vec<FocusEvent>) {
        let mut bytes = std::mem::take(&mut self.pending);
        bytes.extend_from_slice(input);

        let mut kept = Vec::with_capacity(bytes.len());
        let mut events = Vec::new();
        let mut index = 0;

        while index < bytes.len() {
            if bytes[index] != 0x1b {
                kept.push(bytes[index]);
                index += 1;
                continue;
            }

            let remaining = bytes.len() - index;
            if remaining == 1 {
                self.pending.extend_from_slice(&bytes[index..]);
                break;
            }

            if bytes[index + 1] != b'[' {
                kept.push(bytes[index]);
                index += 1;
                continue;
            }

            if remaining == 2 {
                self.pending.extend_from_slice(&bytes[index..]);
                break;
            }

            match bytes[index + 2] {
                b'I' => {
                    events.push(FocusEvent::In);
                    index += 3;
                }
                b'O' => {
                    events.push(FocusEvent::Out);
                    index += 3;
                }
                _ => {
                    // It is another escape sequence; preserve it byte-for-byte.
                    kept.push(bytes[index]);
                    index += 1;
                }
            }
        }

        self.deadline = if self.pending.is_empty() {
            None
        } else {
            Some(now + PARTIAL_REPORT_WAIT)
        };

        (kept, events)
    }

    /// Process bytes already reported readable before checking an expired timeout.
    /// A completed focus report must win over timeout expiration.
    pub fn feed_before_timeout(
        &mut self,
        input: &[u8],
        now: Instant,
    ) -> (Vec<u8>, Vec<FocusEvent>, Vec<u8>) {
        let (bytes, events) = self.feed(input, now);
        let expired = self.flush_if_due(now);
        (bytes, events, expired)
    }

    /// Milliseconds until an incomplete prefix must be passed through as input.
    pub fn poll_timeout_ms(&self, now: Instant) -> Option<u16> {
        let deadline = self.deadline?;
        let left = deadline.saturating_duration_since(now);
        let millis = left.as_millis() + u128::from(left.subsec_nanos() % 1_000_000 != 0);
        Some(millis.min(u128::from(u16::MAX)) as u16)
    }

    /// Releases an incomplete prefix after the short ambiguity window.
    pub fn flush_if_due(&mut self, now: Instant) -> Vec<u8> {
        match self.deadline {
            Some(deadline) if now >= deadline => {
                self.deadline = None;
                std::mem::take(&mut self.pending)
            }
            _ => Vec::new(),
        }
    }
}

/// Notices when output from the shell or a program changes the focus-report
/// mode, so the proxy can switch it back on. A full-screen program turns it off
/// when it exits (`ESC [ ? 1004 l`), which would silence this session for good.
#[derive(Default)]
pub struct ModeWatcher {
    tail: Vec<u8>,
}

impl ModeWatcher {
    /// True when `chunk` (together with the end of the previous chunk) holds
    /// the digits `1004`. Plain text with that number also matches; the cost is
    /// one redundant 8-byte write.
    pub fn mentions_mode(&mut self, chunk: &[u8]) -> bool {
        let mut window = std::mem::take(&mut self.tail);
        window.extend_from_slice(chunk);
        let found = window.windows(4).any(|part| part == b"1004");
        let keep = window.len().saturating_sub(3);
        self.tail = window.split_off(keep);
        found
    }
}

/// One session's published focus state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub pid: u32,
    /// The terminal window has the focus right now.
    pub focused: bool,
    /// Monotonic time of the latest focus-in, in nanoseconds.
    pub last_in: u64,
}

/// Decides whether the session `me` answers a hotkey press, given the other
/// live sessions. Pure, so it can be tested without terminals.
pub fn answers_hotkey(me: &Entry, others: &[Entry]) -> bool {
    let everyone = others.iter().chain(std::iter::once(me));
    let key = |entry: &&Entry| (entry.last_in, entry.pid);

    let winner = everyone
        .clone()
        .filter(|entry| entry.focused)
        .max_by_key(key)
        .or_else(|| everyone.max_by_key(key));

    winner.is_some_and(|winner| winner.pid == me.pid)
}

fn monotonic_ns() -> u64 {
    let mut spec = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `spec` is a valid, writable timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut spec) };
    (spec.tv_sec as u64) * 1_000_000_000 + spec.tv_nsec as u64
}

/// Start time of a process in clock ticks since boot (`/proc/PID/stat`, field
/// 22). Tells a live session from a recycled process id.
fn process_start_time(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name is in parentheses and may hold spaces or parentheses;
    // everything after the last `)` is plain fields, starting at field 3.
    let after_name = stat.rsplit_once(')')?.1;
    after_name.split_whitespace().nth(19)?.parse().ok()
}

fn parse_entry(text: &str) -> Option<(Entry, u64)> {
    let mut fields = text.split_whitespace();
    let pid = fields.next()?.parse().ok()?;
    let focused = match fields.next()? { "1" => true, "0" => false, _ => return None };
    let last_in = fields.next()?.parse().ok()?;
    let start_time = fields.next()?.parse().ok()?;
    Some((
        Entry {
            pid,
            focused,
            last_in,
        },
        start_time,
    ))
}

/// The shared focus registry directory, or `None` when no runtime
/// directory is available.
///
/// The publication primitives below are owned by the authenticated service
/// and the native engine; the terminal proxy interacts with them only
/// through the service, so a binary that compiles this module without the
/// service does not call them directly.
#[allow(dead_code)]
pub fn registry_dir() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty())?;
    Some(Path::new(&runtime).join("cvb").join("focus"))
}

/// Snapshot of positive focus evidence for a registered process.
/// A new focus-in changes the epoch even if the process remains the same.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicationEpoch {
    pid: u32,
    start_time: u64,
    last_in: u64,
}

#[allow(dead_code)]
impl PublicationEpoch {
    pub fn observe(dir: &Path, pid: u32) -> Option<Self> {
        let start_time = process_start_time(pid)?;
        let mut epoch = None;
        for item in fs::read_dir(dir).ok()? {
            let item = item.ok()?;
            let Some(other) = item.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else { continue; };
            let Some(start) = process_start_time(other) else {
                if Path::new(&format!("/proc/{other}")).try_exists().ok()? {
                    return None;
                }
                continue;
            };
            let (entry, recorded_start) = parse_entry(&fs::read_to_string(item.path()).ok()?)?;
            if entry.pid != other { return None; }
            if recorded_start != start { continue; }
            if entry.focused {
                if other != pid || epoch.is_some() { return None; }
                epoch = Some(Self { pid, start_time, last_in: entry.last_in });
            }
        }
        epoch
    }

    pub fn current(pid: u32) -> Option<Self> {
        Self::observe(&registry_dir()?, pid)
    }

    pub fn remains_current(self) -> bool {
        registry_dir().is_some_and(|dir| self.remains_current_at(&dir))
    }

    /// Revalidates against an explicitly named registry, so a grant stays
    /// bound to the directory its evidence was observed from.
    pub fn remains_current_at(self, dir: &Path) -> bool {
        Self::observe(dir, self.pid) == Some(self)
    }
}

/// Service-owned authorization for one clipboard publication.
///
/// Terminal sessions only publish focus *evidence*: asynchronous reports in
/// the shared registry. Authorization is a separate, service-owned grant,
/// minted only after the requesting session is authenticated, and bound to
/// that registered session. The grant travels with a request through every
/// asynchronous queue and is revalidated at the native selection boundary.
/// It is never refreshed: once its binding is gone, the publication must be
/// rejected rather than re-authorized from newer evidence.
///
/// An automatic capture is additionally bound to one focus generation: a
/// focus loss — or a loss followed by reacquisition — ends that generation,
/// and a queued request can never adopt the new one.
///
/// A deliberate user action (repaste, manual request, screen capture,
/// standalone copy) is bound through the explicit-intent policy instead: it
/// needs no focus generation and keeps its authorization as long as the
/// session lives.
///
/// Because terminal focus reports are asynchronous, revalidation proves the
/// evidence at the moment of the check; it cannot prove the compositor's
/// focus at every instant between checks.
#[allow(dead_code)]
#[derive(Clone)]
pub struct PublicationGrant {
    session_id: u64,
    /// Set when the registered session retires, so a queued publication can
    /// never outlive its session.
    retired: Arc<AtomicBool>,
    binding: GrantBinding,
}

#[allow(dead_code)]
#[derive(Clone)]
enum GrantBinding {
    /// Automatic publication: one independently observed focus generation.
    FocusGeneration {
        epoch: PublicationEpoch,
        /// The registry the epoch was observed from.
        dir: PathBuf,
    },
    /// Deliberate user action declared by the session under the
    /// explicit-intent policy.
    ExplicitIntent,
}

#[allow(dead_code)]
impl PublicationGrant {
    /// Mints an authorization bound to a registered session and a focus
    /// generation. Callers must first hold independently observed focus
    /// evidence; the service is the only production minter.
    pub fn new(
        session_id: u64,
        retired: Arc<AtomicBool>,
        epoch: PublicationEpoch,
        dir: PathBuf,
    ) -> Self {
        Self {
            session_id,
            retired,
            binding: GrantBinding::FocusGeneration { epoch, dir },
        }
    }

    /// Mints an authorization for a deliberate user action. Explicit intent
    /// publishes without focus evidence; declaring it is the authenticated
    /// session's statement that the user asked for the publication, so it
    /// is reserved for explicit actions and never attached to automatic
    /// output.
    pub fn new_explicit(session_id: u64, retired: Arc<AtomicBool>) -> Self {
        Self {
            session_id,
            retired,
            binding: GrantBinding::ExplicitIntent,
        }
    }

    /// Whether the binding still holds: the registered session is still
    /// alive, and — for an automatic publication — the focus generation
    /// that authorized it is still current. Missing, malformed, stale or
    /// conflicting evidence denies publication.
    pub fn remains_authorized(&self) -> bool {
        if self.retired.load(Ordering::Acquire) {
            return false;
        }
        match &self.binding {
            GrantBinding::ExplicitIntent => true,
            GrantBinding::FocusGeneration { epoch, dir } => epoch.remains_current_at(dir),
        }
    }

    /// Whether this grant was minted under the explicit-intent policy.
    pub fn is_explicit(&self) -> bool {
        matches!(self.binding, GrantBinding::ExplicitIntent)
    }

    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    /// The registered session's process, for diagnostics only. Explicit
    /// intent grants are not bound to a process's focus evidence.
    pub fn pid(&self) -> Option<u32> {
        match &self.binding {
            GrantBinding::ExplicitIntent => None,
            GrantBinding::FocusGeneration { epoch, .. } => Some(epoch.pid),
        }
    }
}

/// Wake a waiting proxy when another session changes the shared focus
/// registry. Notifications are only wakeups, never authorization: the
/// proxy must re-read the registry and the service still mints its grant.
#[allow(dead_code)]
pub struct FocusChangeWatcher {
    fd: OwnedFd,
}

#[allow(dead_code)]
impl FocusChangeWatcher {
    fn new(dir: &Path) -> io::Result<Self> {
        let path = std::ffi::CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid focus directory"))?;
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: inotify_init1 returned a fresh, owned descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let watch = unsafe {
            libc::inotify_add_watch(
                fd.as_raw_fd(),
                path.as_ptr(),
                libc::IN_MOVED_TO
                    | libc::IN_MOVED_FROM
                    | libc::IN_CLOSE_WRITE
                    | libc::IN_DELETE
                    | libc::IN_DELETE_SELF
                    | libc::IN_MOVE_SELF,
            )
        };
        if watch < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd })
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// Consume one bounded batch. Overflow also wakes the recheck. A removed
    /// watch switches the caller to its pending-only fallback.
    pub fn drain(&self) -> io::Result<()> {
        let mut buffer = [0u8; 4096];
        let size = loop {
            // SAFETY: the buffer is writable and the descriptor is owned.
            let size = unsafe {
                libc::read(self.fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len())
            };
            if size >= 0 {
                break size as usize;
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => return Ok(()),
                _ => return Err(error),
            }
        };
        if size == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "focus watch closed",
            ));
        }
        let header = std::mem::size_of::<libc::inotify_event>();
        let mut offset = 0;
        while offset + header <= size {
            // SAFETY: complete event header, not necessarily aligned.
            let event = unsafe {
                std::ptr::read_unaligned(buffer.as_ptr().add(offset).cast::<libc::inotify_event>())
            };
            if event.mask & (libc::IN_IGNORED | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "focus registry watch removed",
                ));
            }
            offset = offset.saturating_add(header + event.len as usize);
        }
        Ok(())
    }
}

/// This session's entry in the registry directory.
pub struct FocusRegistry {
    dir: PathBuf,
    me: Entry,
    start_time: u64,
    evidence_valid: bool,
}

impl FocusRegistry {
    /// `None` when the selection is off (`CVB_FOCUS=off`) or there is no
    /// runtime directory; the session then answers every hotkey press.
    pub fn new() -> Option<Self> {
        if let Some(value) = std::env::var_os("CVB_FOCUS") {
            let value = value.to_string_lossy().to_ascii_lowercase();
            if matches!(value.as_str(), "off" | "0" | "false" | "no") {
                return None;
            }
        }

        let runtime = std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty())?;
        let dir = Path::new(&runtime).join("cvb").join("focus");
        Self::with_dir(dir, std::process::id())
    }

    /// Opens the registry without assuming that the terminal has focus.
    pub fn with_dir(dir: PathBuf, pid: u32) -> Option<Self> {
        fs::create_dir_all(&dir).ok()?;
        let start_time = process_start_time(pid)?;
        let registry = Self {
            dir,
            me: Entry {
                pid,
                focused: false,
                last_in: monotonic_ns(),
            },
            start_time,
            evidence_valid: false,
        };
        registry.remove_stale();
        registry.publish().ok()?;
        Some(registry)
    }

    #[allow(dead_code)]
    pub fn watch_changes(&self) -> io::Result<FocusChangeWatcher> {
        FocusChangeWatcher::new(&self.dir)
    }

    pub fn handle(&mut self, event: FocusEvent) {
        match event {
            FocusEvent::In => {
                self.me.focused = true;
                self.me.last_in = monotonic_ns();
            }
            FocusEvent::Out => self.me.focused = false,
        }
        self.evidence_valid = self.publish().is_ok();
        if !self.evidence_valid {
            self.me.focused = false;
        }
    }

    /// A terminal mode interruption invalidates previous focus evidence.
    /// Re-enabling reports does not establish focus; wait for a new report.
    pub fn invalidate(&mut self) {
        self.evidence_valid = false;
        self.me.focused = false;
        let _ = self.publish();
    }

    /// Whether this terminal window currently has keyboard focus.
    pub fn is_focused(&self) -> bool {
        self.evidence_valid && self.me.focused
    }

    /// Automatic publication requires confirmed, uncontested focus evidence.
    /// Unlike hotkey selection, registry errors must deny publication.
    pub fn may_publish(&self) -> bool {
        if !self.is_focused() {
            return false;
        }
        let Ok(entries) = fs::read_dir(&self.dir) else { return false; };
        let mut own_seen = false;
        for item in entries {
            let Ok(item) = item else { return false; };
            let Some(pid) = item.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else { continue; };
            let Some(start) = process_start_time(pid) else { continue; };
            let Some((entry, recorded_start)) = fs::read_to_string(item.path()).ok().and_then(|text| parse_entry(&text)) else { return false; };
            if entry.pid != pid { return false; }
            if recorded_start != start { continue; }
            if pid == self.me.pid {
                own_seen = entry == self.me && recorded_start == self.start_time;
            } else if entry.focused {
                return false;
            }
        }
        own_seen
    }

    /// Does this session answer the hotkey that was just pressed? Errors count
    /// as yes.
    pub fn answers_hotkey(&self) -> bool {
        let Some(others) = self.read_others() else {
            return true;
        };
        answers_hotkey(&self.me, &others)
    }

    fn file(&self, pid: u32) -> PathBuf {
        self.dir.join(pid.to_string())
    }

    fn publish(&self) -> std::io::Result<()> {
        let temporary = self.dir.join(format!("{}.tmp", self.me.pid));
        let text = format!(
            "{} {} {} {}\n",
            self.me.pid,
            u8::from(self.me.focused),
            self.me.last_in,
            self.start_time
        );
        let mut file = fs::File::create(&temporary)?;
        file.write_all(text.as_bytes())?;
        drop(file);
        fs::rename(temporary, self.file(self.me.pid))
    }

    /// Entries of the other live sessions. Files of sessions that are gone,
    /// including ones whose process id was reused, are deleted.
    fn read_others(&self) -> Option<Vec<Entry>> {
        let mut others = Vec::new();

        for item in fs::read_dir(&self.dir).ok()? {
            let path = item.ok()?.path();
            let Some(pid) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            if pid == self.me.pid {
                continue;
            }

            let live = fs::read_to_string(&path)
                .ok()
                .and_then(|text| parse_entry(&text))
                .filter(|(entry, start_time)| {
                    entry.pid == pid && process_start_time(pid) == Some(*start_time)
                });
            match live {
                Some((entry, _)) => others.push(entry),
                None => {
                    let _ = fs::remove_file(&path);
                }
            }
        }

        Some(others)
    }

    fn remove_stale(&self) {
        let _ = self.read_others();
    }
}

impl Drop for FocusRegistry {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.file(self.me.pid));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(pid: u32, focused: bool, last_in: u64) -> Entry {
        Entry {
            pid,
            focused,
            last_in,
        }
    }

    #[test]
    fn strips_focus_reports_and_keeps_everything_else() {
        let mut parser = ReportParser::default();
        let now = Instant::now();
        let (kept, events) = parser.feed(b"ab\x1b[Ocd\x1b[Ief", now);
        assert_eq!(kept, b"abcdef");
        assert_eq!(events, vec![FocusEvent::Out, FocusEvent::In]);

        // Other escape sequences and a lone Escape pass through unchanged.
        let (kept, events) = parser.feed(b"\x1b[A\x1b\x1b[1;5C", now);
        assert_eq!(kept, b"\x1b[A\x1b\x1b[1;5C");
        assert!(events.is_empty());

        let (kept, events) = parser.feed(b"\x1b[I", now);
        assert!(kept.is_empty());
        assert_eq!(events, vec![FocusEvent::In]);
    }

    #[test]
    fn recognizes_focus_reports_split_at_every_byte_boundary() {
        for report in [b"\x1b[I".as_slice(), b"\x1b[O".as_slice()] {
            for split in 1..report.len() {
                let mut parser = ReportParser::default();
                let now = Instant::now();
                let (first_bytes, first_events) = parser.feed(&report[..split], now);
                assert!(first_bytes.is_empty());
                assert!(first_events.is_empty());

                let (second_bytes, second_events) = parser.feed(&report[split..], now);
                assert!(second_bytes.is_empty());
                assert_eq!(
                    second_events,
                    vec![if report[2] == b'I' {
                        FocusEvent::In
                    } else {
                        FocusEvent::Out
                    }]
                );
            }
        }
    }

    #[test]
    fn preserves_non_focus_escape_sequences_split_across_reads() {
        let mut parser = ReportParser::default();
        let now = Instant::now();
        let (first, first_events) = parser.feed(b"before\x1b[", now);
        assert_eq!(first, b"before");
        assert!(first_events.is_empty());

        let (second, second_events) = parser.feed(b"Aafter", now);
        assert_eq!(second, b"\x1b[Aafter");
        assert!(second_events.is_empty());
    }

    #[test]
    fn handles_multiple_split_reports_and_surrounding_input() {
        let mut parser = ReportParser::default();
        let now = Instant::now();
        let (first, first_events) = parser.feed(b"x\x1b[O\x1b", now);
        assert_eq!(first, b"x");
        assert_eq!(first_events, vec![FocusEvent::Out]);

        let (second, second_events) = parser.feed(b"[Iy", now);
        assert_eq!(second, b"y");
        assert_eq!(second_events, vec![FocusEvent::In]);
    }

    #[test]
    fn releases_a_standalone_escape_prefix_after_short_wait() {
        let mut parser = ReportParser::default();
        let now = Instant::now();
        let (bytes, events) = parser.feed(b"\x1b", now);
        assert!(bytes.is_empty());
        assert!(events.is_empty());
        assert_eq!(parser.poll_timeout_ms(now), Some(30));

        assert!(
            parser
                .flush_if_due(now + Duration::from_millis(29))
                .is_empty()
        );
        assert_eq!(
            parser.flush_if_due(now + Duration::from_millis(30)),
            b"\x1b"
        );
        assert_eq!(
            parser.poll_timeout_ms(now + Duration::from_millis(30)),
            None
        );
    }

    #[test]
    fn completing_report_wins_over_expired_timeout() {
        let mut parser = ReportParser::default();
        let start = Instant::now();

        let (bytes, events) = parser.feed(b"\x1b[", start);
        assert!(bytes.is_empty());
        assert!(events.is_empty());

        // Simulate stdin becoming readable just as the deadline expires.
        let deadline = start + PARTIAL_REPORT_WAIT;
        let (bytes, events) = parser.feed(b"I", deadline);

        assert!(bytes.is_empty());
        assert_eq!(events, vec![FocusEvent::In]);

        // The consumed prefix must not subsequently be released as input.
        assert!(parser.flush_if_due(deadline).is_empty());
    }

    #[test]
    fn notices_the_mode_number_even_across_reads() {
        let mut watcher = ModeWatcher::default();
        assert!(!watcher.mentions_mode(b"hello \x1b[?25h"));
        assert!(watcher.mentions_mode(b"\x1b[?1004l"));
        assert!(!watcher.mentions_mode(b"plain"));
        assert!(!watcher.mentions_mode(b"\x1b[?10"));
        assert!(watcher.mentions_mode(b"04l"));
        // The same digits are not found twice.
        assert!(!watcher.mentions_mode(b"x"));
    }

    #[test]
    fn the_focused_session_answers_and_nobody_else() {
        let me = entry(10, true, 500);
        let other = entry(20, false, 900);
        assert!(answers_hotkey(&me, std::slice::from_ref(&other)));
        assert!(!answers_hotkey(&other, &[me]));
    }

    #[test]
    fn without_focus_the_most_recently_focused_session_answers() {
        let old = entry(10, false, 100);
        let newer = entry(20, false, 200);
        assert!(!answers_hotkey(&old, std::slice::from_ref(&newer)));
        assert!(answers_hotkey(&newer, &[old]));
    }

    #[test]
    fn a_single_session_always_answers() {
        assert!(answers_hotkey(&entry(10, false, 0), &[]));
        assert!(answers_hotkey(&entry(10, true, 5), &[]));
    }

    #[test]
    fn two_focused_entries_resolve_to_the_later_focus_in() {
        let a = entry(10, true, 100);
        let b = entry(20, true, 200);
        assert!(!answers_hotkey(&a, std::slice::from_ref(&b)));
        assert!(answers_hotkey(&b, &[a]));
    }

    #[test]
    fn exactly_one_of_three_sessions_answers() {
        let all = [entry(1, false, 30), entry(2, false, 10), entry(3, true, 20)];
        let answering: Vec<u32> = all
            .iter()
            .filter(|me| {
                let others: Vec<Entry> = all.iter().filter(|e| e.pid != me.pid).cloned().collect();
                answers_hotkey(me, &others)
            })
            .map(|me| me.pid)
            .collect();
        assert_eq!(answering, vec![3]);
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cvb-focus-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn registry_follows_focus_events_and_ignores_dead_sessions() {
        let dir = temp_dir("registry");
        let me = std::process::id();
        let parent = std::os::unix::process::parent_id();

        let mut registry = FocusRegistry::with_dir(dir.clone(), me).unwrap();
        assert!(registry.answers_hotkey(), "alone");
        assert!(!registry.is_focused());
        assert!(!registry.may_publish());

        // The parent process stands in for a second live session.
        let parent_start = process_start_time(parent).unwrap();
        let publish_parent = |focused: u8, last_in: u64| {
            fs::write(
                dir.join(parent.to_string()),
                format!("{parent} {focused} {last_in} {parent_start}\n"),
            )
            .unwrap();
        };

        publish_parent(1, monotonic_ns() + 1_000_000_000);
        registry.handle(FocusEvent::Out);
        assert!(!registry.is_focused());
        assert!(
            !registry.answers_hotkey(),
            "the other session has the focus"
        );

        publish_parent(0, 1);
        assert!(
            registry.answers_hotkey(),
            "nobody focused; this one was last"
        );

        registry.handle(FocusEvent::In);
        assert!(registry.is_focused());
        assert!(registry.may_publish());
        publish_parent(1, monotonic_ns());
        assert!(!registry.may_publish());
        publish_parent(0, 1);
        assert!(registry.may_publish());
        assert!(registry.answers_hotkey());

        // A file of a finished process is deleted and ignored.
        let mut finished = std::process::Command::new("true").spawn().unwrap();
        let dead = finished.id();
        finished.wait().unwrap();
        fs::write(
            dir.join(dead.to_string()),
            format!("{dead} 1 {} 1\n", u64::MAX),
        )
        .unwrap();
        assert!(registry.answers_hotkey());
        assert!(!dir.join(dead.to_string()).exists());

        // A recycled process id (wrong start time) is ignored too.
        fs::write(
            dir.join(parent.to_string()),
            format!("{parent} 1 {} {}\n", u64::MAX, parent_start + 1),
        )
        .unwrap();
        assert!(registry.answers_hotkey());
        assert!(!dir.join(parent.to_string()).exists());

        drop(registry);
        assert!(
            !dir.join(me.to_string()).exists(),
            "own file removed on exit"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn focus_registry_watch_wakes_for_peer_rename_without_authorizing_contested_focus() {
        let dir = temp_dir("peer-wakeup");
        let me = std::process::id();
        let peer = std::os::unix::process::parent_id();
        let mut registry = FocusRegistry::with_dir(dir.clone(), me).unwrap();
        let watcher = registry.watch_changes().unwrap();
        registry.handle(FocusEvent::In);
        watcher.drain().unwrap();
        let publish_peer = |focused: u8| {
            let path = dir.join(format!("{peer}.tmp"));
            fs::write(
                &path,
                format!(
                    "{peer} {focused} {} {}\n",
                    monotonic_ns(),
                    process_start_time(peer).unwrap()
                ),
            )
            .unwrap();
            fs::rename(path, dir.join(peer.to_string())).unwrap();
        };
        let poll_ready = || {
            let mut descriptor = libc::pollfd {
                fd: watcher.as_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            assert_eq!(unsafe { libc::poll(&mut descriptor, 1, 1000) }, 1);
            assert_ne!(descriptor.revents & libc::POLLIN, 0);
            watcher.drain().unwrap();
        };
        publish_peer(1);
        poll_ready();
        assert!(!registry.may_publish(), "a wakeup is not authorization");
        assert!(PublicationEpoch::observe(&dir, me).is_none());
        publish_peer(0);
        poll_ready();
        assert!(registry.may_publish(), "the waiting session can now retry");
        assert!(PublicationEpoch::observe(&dir, me).is_some());
        let mut fd = libc::pollfd {
            fd: watcher.as_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(
            unsafe { libc::poll(&mut fd, 1, 0) },
            0,
            "watch is drained, not a busy loop"
        );
        drop(registry);
        drop(watcher);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn interruption_requires_fresh_focus_evidence() {
        let dir = temp_dir("interruption");
        let mut registry = FocusRegistry::with_dir(dir.clone(), std::process::id()).unwrap();
        registry.handle(FocusEvent::In);
        assert!(registry.may_publish());
        registry.invalidate();
        assert!(!registry.may_publish());
        registry.handle(FocusEvent::Out);
        assert!(!registry.may_publish());
        registry.handle(FocusEvent::In);
        assert!(registry.may_publish());
        drop(registry);
        let _ = fs::remove_dir_all(&dir);
    }

    fn observed_epoch(dir: &Path) -> PublicationEpoch {
        PublicationEpoch::observe(dir, std::process::id())
            .expect("the focused registry entry must yield an epoch")
    }

    #[test]
    fn a_grant_is_revoked_when_its_session_retires() {
        let dir = temp_dir("grant-retirement");
        let mut registry = FocusRegistry::with_dir(dir.clone(), std::process::id()).unwrap();
        registry.handle(FocusEvent::In);
        let epoch = observed_epoch(&dir);
        let retired = Arc::new(AtomicBool::new(false));
        let grant = PublicationGrant::new(7, Arc::clone(&retired), epoch, dir.clone());
        assert!(grant.remains_authorized());
        assert!(!grant.is_explicit());

        retired.store(true, Ordering::Release);
        assert!(
            !grant.remains_authorized(),
            "a retired session must not authorize a queued publication"
        );

        drop(registry);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_intent_publishes_without_focus_evidence() {
        let dir = temp_dir("grant-explicit");
        let retired = Arc::new(AtomicBool::new(false));
        let grant = PublicationGrant::new_explicit(9, Arc::clone(&retired));
        assert!(grant.is_explicit());
        assert!(grant.remains_authorized());
        assert_eq!(grant.pid(), None);

        // Focus loss and conflicting registry state cannot end an explicit
        // authorization; only session retirement can.
        let mut other = FocusRegistry::with_dir(dir.clone(), std::process::id()).unwrap();
        other.handle(FocusEvent::In);
        other.handle(FocusEvent::Out);
        drop(other);
        assert!(grant.remains_authorized());

        retired.store(true, Ordering::Release);
        assert!(!grant.remains_authorized());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_grant_does_not_survive_focus_loss_or_a_reacquired_generation() {
        let dir = temp_dir("grant-generation");
        let mut registry = FocusRegistry::with_dir(dir.clone(), std::process::id()).unwrap();
        registry.handle(FocusEvent::In);
        let grant = PublicationGrant::new(
            1,
            Arc::new(AtomicBool::new(false)),
            observed_epoch(&dir),
            dir.clone(),
        );
        assert!(grant.remains_authorized());

        registry.handle(FocusEvent::Out);
        assert!(
            !grant.remains_authorized(),
            "focus loss revokes the bound generation"
        );

        registry.handle(FocusEvent::In);
        assert!(
            !grant.remains_authorized(),
            "reacquired focus is a new generation, never a replacement authorization"
        );

        // The registry itself is focused again; only a newly minted grant
        // may use that evidence, and the stale one stays stale.
        assert!(observed_epoch(&dir).remains_current_at(&dir));
        assert!(!grant.remains_authorized());

        drop(registry);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_grant_is_denied_without_usable_registry_evidence() {
        let dir = temp_dir("grant-unusable");

        // No registry entry at all.
        let none = PublicationEpoch::observe(&dir, std::process::id());
        assert_eq!(none, None);

        // An unfocused entry is not evidence for publication.
        let registry = FocusRegistry::with_dir(dir.clone(), std::process::id()).unwrap();
        assert_eq!(PublicationEpoch::observe(&dir, std::process::id()), None);

        // A malformed entry denies rather than fails open.
        fs::write(dir.join(std::process::id().to_string()), "not an entry\n").unwrap();
        assert_eq!(PublicationEpoch::observe(&dir, std::process::id()), None);

        drop(registry);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn conflicting_focus_claims_deny_a_grant() {
        let dir = temp_dir("grant-conflict");
        let pid = std::process::id();
        let parent = std::os::unix::process::parent_id();
        let parent_start = process_start_time(parent).unwrap();

        let mut mine = FocusRegistry::with_dir(dir.clone(), pid).unwrap();
        mine.handle(FocusEvent::In);
        assert!(PublicationEpoch::observe(&dir, pid).is_some());

        // A second live session claiming focus at the same time is
        // conflicting evidence: no grant may be minted from it.
        fs::write(
            dir.join(parent.to_string()),
            format!("{parent} 1 {} {parent_start}\n", monotonic_ns()),
        )
        .unwrap();
        assert_eq!(
            PublicationEpoch::observe(&dir, pid),
            None,
            "contested focus evidence must deny publication"
        );

        // The claim withdrawn, the uncontested evidence grants again.
        fs::write(
            dir.join(parent.to_string()),
            format!("{parent} 0 1 {parent_start}\n"),
        )
        .unwrap();
        assert!(PublicationEpoch::observe(&dir, pid).is_some());

        drop(mine);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_registry_lets_the_session_answer() {
        let dir = temp_dir("unreadable");
        let registry = FocusRegistry::with_dir(dir.clone(), std::process::id()).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(registry.answers_hotkey());
        assert!(!registry.may_publish());
    }
}
