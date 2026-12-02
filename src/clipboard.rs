use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

// Maximum text offer accepted for session-local clipboard recovery.
const SNAPSHOT_LIMIT: usize = 16 * 1024 * 1024;
const SNAPSHOT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(750);

/// Preserve the exact text offer, including trailing whitespace.
/// Empty successful offers are distinct from unavailable or non-text offers.
pub(crate) fn snapshot_clipboard() -> Result<Vec<u8>, String> {
    snapshot_clipboard_with("wl-paste", SNAPSHOT_LIMIT, SNAPSHOT_TIMEOUT)
}

fn snapshot_clipboard_with(
    executable: &str,
    limit: usize,
    timeout: std::time::Duration,
) -> Result<Vec<u8>, String> {
    use nix::poll::{PollFd, PollFlags, poll};
    use std::os::fd::AsFd;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let started = Instant::now();
    let mut child = Command::new(executable)
        .args(["--no-newline", "--type", "text/plain"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("CVB: unable to start wl-paste: {error}"))?;

    let result = (|| {
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| "CVB: wl-paste stdout unavailable".to_string())?;
        let mut contents = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let remaining = timeout
                .checked_sub(started.elapsed())
                .ok_or_else(|| "CVB: wl-paste timed out".to_string())?;
            let timeout_ms = remaining.as_millis().max(1).min(u128::from(u16::MAX)) as u16;
            let mut fds = [PollFd::new(
                stdout.as_fd(),
                PollFlags::POLLIN | PollFlags::POLLHUP,
            )];
            match poll(&mut fds, timeout_ms) {
                Ok(0) => continue,
                Ok(_) => {}
                Err(nix::errno::Errno::EINTR) => continue,
                Err(error) => return Err(format!("CVB: wl-paste polling failed: {error}")),
            }
            let count = match stdout.read(&mut buf) {
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(format!("CVB: wl-paste read failed: {error}")),
            };
            if count == 0 {
                break;
            }
            if count > limit.saturating_sub(contents.len()) {
                return Err("CVB: clipboard text exceeds snapshot limit".to_string());
            }
            contents.extend_from_slice(&buf[..count]);
        }
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(contents),
                Ok(Some(_)) => return Err("CVB: no readable text clipboard offer".to_string()),
                Ok(None) if started.elapsed() < timeout => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(None) => return Err("CVB: wl-paste timed out".to_string()),
                Err(error) => return Err(format!("CVB: wl-paste wait failed: {error}")),
            }
        }
    })();

    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ClipboardBuffer {
    contents: Vec<u8>,
}

const DEFAULT_COPY_LIMIT: usize = 9_750;

pub(crate) fn configured_copy_limit() -> usize {
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join(".config"))
        });

    let Some(config_dir) = config_dir else {
        eprintln!(
            "CVB: unable to determine config directory; using default limit {DEFAULT_COPY_LIMIT}"
        );
        return DEFAULT_COPY_LIMIT;
    };

    load_copy_limit(&config_dir.join("cvb").join("limit"))
}

fn load_copy_limit(path: &Path) -> usize {
    if !path.exists() {
        let Some(parent) = path.parent() else {
            eprintln!("CVB: invalid limit config path; using default limit {DEFAULT_COPY_LIMIT}");
            return DEFAULT_COPY_LIMIT;
        };

        if let Err(error) = fs::create_dir_all(parent) {
            eprintln!(
                "CVB: unable to create limit config directory: {error}; using default limit {DEFAULT_COPY_LIMIT}"
            );
            return DEFAULT_COPY_LIMIT;
        }

        let initial_contents = format!("{}{}", DEFAULT_COPY_LIMIT, char::from(10));
        if let Err(error) = fs::write(path, initial_contents) {
            eprintln!(
                "CVB: unable to initialize limit config: {error}; using default limit {DEFAULT_COPY_LIMIT}"
            );
            return DEFAULT_COPY_LIMIT;
        }
    }

    match fs::read_to_string(path) {
        Ok(contents) => match contents.trim().parse::<usize>() {
            Ok(limit) if limit > 0 => limit,
            _ => {
                eprintln!(
                    "CVB: invalid limit in {}; using default limit {DEFAULT_COPY_LIMIT}",
                    path.display()
                );
                DEFAULT_COPY_LIMIT
            }
        },
        Err(error) => {
            eprintln!(
                "CVB: unable to read {}: {error}; using default limit {DEFAULT_COPY_LIMIT}",
                path.display()
            );
            DEFAULT_COPY_LIMIT
        }
    }
}
fn chunk_prefix(number: usize, total: usize, final_part: bool) -> String {
    if final_part {
        format!(
            "Message part {number} of {total} (this is the final part).\nAll parts have now been sent. Please consider this part together with the earlier parts and respond to the complete request.\n---\n"
        )
    } else {
        format!(
            "Message part {number} of {total} (more parts are coming).\nPlease wait for the remaining parts before analyzing or responding. Briefly acknowledge receipt of this part.\n---\n"
        )
    }
}

fn split_chunk_payloads(
    text: &str,
    limit: usize,
    total_guess: usize,
) -> Result<Vec<String>, String> {
    let mut chunks = Vec::new();
    let mut remaining = text;

    while !remaining.is_empty() {
        let number = chunks.len() + 1;
        let intermediate = chunk_prefix(number, total_guess, false);
        let final_prefix = chunk_prefix(number, total_guess, true);
        let overhead = intermediate
            .chars()
            .count()
            .max(final_prefix.chars().count());

        let available = limit
            .checked_sub(overhead)
            .ok_or_else(|| "CVB: chunk framing exceeds the configured limit".to_string())?;

        if available == 0 {
            return Err("CVB: chunk framing leaves no room for content".to_string());
        }

        let mut end = remaining
            .char_indices()
            .nth(available)
            .map(|(index, _)| index)
            .unwrap_or(remaining.len());

        if end == 0 {
            return Err("CVB: unable to make progress while splitting capture".to_string());
        }

        if end < remaining.len() {
            let candidate = &remaining[..end];

            if let Some(index) = candidate.rfind('\n') {
                end = index + 1;
            } else if let Some(index) = candidate.rfind(' ') {
                end = index + 1;
            }
        }

        if end == 0 {
            return Err("CVB: unable to make progress while splitting capture".to_string());
        }

        chunks.push(remaining[..end].to_string());
        remaining = &remaining[end..];
    }

    Ok(chunks)
}

pub(crate) fn chunk_messages(text: &str, limit: usize) -> Result<Vec<String>, String> {
    if text.chars().count() <= limit {
        return Ok(vec![text.to_string()]);
    }

    let mut total_guess = 2;

    loop {
        let chunks = split_chunk_payloads(text, limit, total_guess)?;
        let actual_total = chunks.len();

        if actual_total == total_guess {
            return Ok(chunks
                .into_iter()
                .enumerate()
                .map(|(index, chunk)| {
                    let number = index + 1;
                    let prefix = chunk_prefix(number, actual_total, number == actual_total);
                    format!("{prefix}{chunk}")
                })
                .collect());
        }

        total_guess = actual_total;
    }
}

/// The latest completed capture, whether or not it reached the clipboard.
static LAST_COPY: std::sync::Mutex<Option<Vec<u8>>> = std::sync::Mutex::new(None);

pub(crate) fn remember(buffer: &ClipboardBuffer) {
    if let Ok(mut last) = LAST_COPY.lock() {
        *last = Some(buffer.as_bytes().to_vec());
    }
}

/// The latest completed capture, if any.
pub(crate) fn last_copy() -> Option<ClipboardBuffer> {
    LAST_COPY
        .lock()
        .ok()
        .and_then(|last| last.clone())
        .map(ClipboardBuffer::new)
}

/// Transitional synchronous publisher used only by the interactive chunk pager
/// and shutdown finalization. Normal proxy captures are dispatched through the
/// authenticated native clipboard IPC path in `ClipboardDispatch`.
pub(crate) fn process_legacy(buffer: &ClipboardBuffer) -> Result<(), String> {
    remember(buffer);
    process_with(
        buffer,
        configured_copy_limit(),
        copy_to_clipboard,
        copy_chunk_sequence,
    )
}

/// Transitional synchronous chunk-pager entry point. Its clipboard transport
/// remains on wl-clipboard until the pager itself is driven by the proxy poll loop.
pub(crate) fn process_legacy_with_outcome(
    buffer: &ClipboardBuffer,
) -> Result<ChunkSequenceOutcome, String> {
    remember(buffer);
    process_with_outcome_using(
        buffer,
        configured_copy_limit(),
        copy_to_clipboard,
        |chunks| {
            use std::os::fd::AsFd;

            let stdin = std::io::stdin();
            let _terminal = ChunkKeyTerminal::enter_on(stdin.as_fd());

            copy_chunk_sequence_with_outcome(chunks, copy_to_clipboard, || {
                let first = read_stdin_byte()?;
                Ok(decode_chunk_key(first, || {
                    read_stdin_byte_within(ESCAPE_SEQUENCE_TIMEOUT_MS)
                }))
            })
        },
    )
}

fn process_with_outcome_using<C, S>(
    buffer: &ClipboardBuffer,
    limit: usize,
    mut copy: C,
    mut copy_sequence: S,
) -> Result<ChunkSequenceOutcome, String>
where
    C: FnMut(&ClipboardBuffer) -> Result<(), String>,
    S: FnMut(&[String]) -> Result<ChunkSequenceOutcome, String>,
{
    let text = match std::str::from_utf8(buffer.as_bytes()) {
        Ok(text) => text,
        Err(_) if buffer.len() < limit => {
            copy(buffer)?;
            return Ok(ChunkSequenceOutcome::Completed);
        }
        Err(_) => {
            return Err(
                "CVB: oversized capture is not valid UTF-8; cannot split it safely".to_string(),
            );
        }
    };

    let chunks = chunk_messages(text, limit)?;

    if chunks.len() == 1 {
        copy(buffer)?;
        return Ok(ChunkSequenceOutcome::Completed);
    }

    copy_sequence(&chunks)
}

/// Whether `process` will hand this buffer to the interactive chunk pager
/// rather than copy it in one piece.
pub(crate) fn needs_chunking(buffer: &ClipboardBuffer) -> bool {
    std::str::from_utf8(buffer.as_bytes())
        .map(|text| text.chars().count() > configured_copy_limit())
        .unwrap_or(false)
}

fn process_with<C, S>(
    buffer: &ClipboardBuffer,
    limit: usize,
    mut copy: C,
    mut copy_sequence: S,
) -> Result<(), String>
where
    C: FnMut(&ClipboardBuffer) -> Result<(), String>,
    S: FnMut(&[String]) -> Result<(), String>,
{
    let text = match std::str::from_utf8(buffer.as_bytes()) {
        Ok(text) => text,
        Err(_) if buffer.len() < limit => return copy(buffer),
        Err(_) => {
            return Err(
                "CVB: oversized capture is not valid UTF-8; cannot split it safely".to_string(),
            );
        }
    };

    let chunks = chunk_messages(text, limit)?;

    if chunks.len() == 1 {
        return copy(buffer);
    }

    copy_sequence(&chunks)
}

const ESCAPE_SEQUENCE_TIMEOUT_MS: u16 = 50;
const PROGRESS_BAR_MAX_CELLS: usize = 30;
const MAX_BUFFERED_CHUNK_INPUT: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChunkKey {
    /// Space: next part; finishes after the last part.
    Space,
    Left,
    Right,
    Quit,
    Cancel,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChunkSequenceOutcome {
    Completed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChunkMove {
    To(usize),
    Done,
    Cancel,
    Ignore,
}

fn navigate(index: usize, total: usize, key: ChunkKey) -> ChunkMove {
    let has_next = index + 1 < total;

    match key {
        ChunkKey::Space if has_next => ChunkMove::To(index + 1),
        ChunkKey::Space => ChunkMove::Done,
        ChunkKey::Right if has_next => ChunkMove::To(index + 1),
        ChunkKey::Right => ChunkMove::Ignore,
        ChunkKey::Left => ChunkMove::To(index.saturating_sub(1)),
        ChunkKey::Quit if index + 1 == total => ChunkMove::Done,
        ChunkKey::Quit | ChunkKey::Cancel => ChunkMove::Cancel,
        ChunkKey::Other => ChunkMove::Ignore,
    }
}

/// Decodes one key press. `first` is the byte already read; `next` supplies
/// follow-up bytes of an escape sequence and returns `None` when none arrive
/// in time (so a lone Escape is distinguishable from an arrow key).
fn decode_chunk_key(first: u8, mut next: impl FnMut() -> Option<u8>) -> ChunkKey {
    match first {
        b' ' => ChunkKey::Space,
        b'q' | b'Q' => ChunkKey::Quit,
        0x03 => ChunkKey::Cancel,
        0x1b => match next() {
            Some(b'[') => decode_csi(&mut next),
            Some(b'O') => match next() {
                Some(b'C') => ChunkKey::Right,
                Some(b'D') => ChunkKey::Left,
                _ => ChunkKey::Other,
            },
            _ => ChunkKey::Other,
        },
        _ => ChunkKey::Other,
    }
}

fn decode_csi(next: &mut impl FnMut() -> Option<u8>) -> ChunkKey {
    // Parameter and intermediate bytes (0x20..=0x3f) precede the final byte
    // (0x40..=0x7e). Consume the whole sequence so modified or unrelated keys
    // (Ctrl+Right, Up, Delete, ...) never leak their tail bytes as key presses.
    let mut parameters = 0;

    loop {
        match next() {
            Some(b'C') if parameters == 0 => return ChunkKey::Right,
            Some(b'D') if parameters == 0 => return ChunkKey::Left,
            Some(0x20..=0x3f) if parameters < 16 => parameters += 1,
            _ => return ChunkKey::Other,
        }
    }
}

fn progress_bar(index: usize, total: usize) -> String {
    let cells = total.clamp(1, PROGRESS_BAR_MAX_CELLS);
    let current = if total <= PROGRESS_BAR_MAX_CELLS {
        index
    } else {
        index * cells / total
    };

    (0..cells)
        .map(|cell| match cell.cmp(&current) {
            std::cmp::Ordering::Less => '=',
            std::cmp::Ordering::Equal => 'O',
            std::cmp::Ordering::Greater => '-',
        })
        .collect()
}

pub(crate) fn chunk_status_line(index: usize, total: usize) -> String {
    let bar = progress_bar(index, total);
    let number = index + 1;

    if number == total {
        format!("[{bar}]({number}/{total}) \u{2190} back, Space/q done")
    } else {
        format!("[{bar}]({number}/{total}) \u{2190}/\u{2192} Space next, q cancel")
    }
}

fn read_stdin_byte() -> Result<u8, String> {
    use std::os::fd::{FromRawFd, RawFd};

    // Read fd 0 directly: std's buffered Stdin could swallow the tail of an
    // escape sequence, which would then be invisible to the poll() timeout.
    let mut stdin = std::mem::ManuallyDrop::new(unsafe { fs::File::from_raw_fd(0 as RawFd) });
    let mut byte = [0u8; 1];

    loop {
        match stdin.read(&mut byte) {
            Ok(1) => return Ok(byte[0]),
            Ok(_) => {
                return Err("CVB: unable to read chunk control key: end of input".to_string());
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(format!("CVB: unable to read chunk control key: {error}"));
            }
        }
    }
}

fn read_stdin_byte_within(timeout_ms: u16) -> Option<u8> {
    use std::os::fd::AsFd;

    let stdin = std::io::stdin();
    let mut fds = [nix::poll::PollFd::new(
        stdin.as_fd(),
        nix::poll::PollFlags::POLLIN,
    )];

    match nix::poll::poll(&mut fds, timeout_ms) {
        Ok(ready) if ready > 0 => read_stdin_byte().ok(),
        _ => None,
    }
}

/// Switches a cooked terminal to unbuffered, no-echo input for the duration
/// of the chunk sequence, and restores it on drop. When CVB runs inside its
/// own raw-mode pty wrapper the terminal is already non-canonical, so nothing
/// is changed. ISIG is cleared so Ctrl+C arrives as a key and the terminal is
/// always restored by `Drop` rather than left half-configured by a signal.
struct ChunkKeyTerminal {
    fd: std::os::fd::OwnedFd,
    original: nix::sys::termios::Termios,
}

impl ChunkKeyTerminal {
    fn enter_on(fd: std::os::fd::BorrowedFd<'_>) -> Option<Self> {
        use nix::sys::termios::{self, LocalFlags, SetArg, SpecialCharacterIndices};

        let original = termios::tcgetattr(fd).ok()?;

        if !original.local_flags.contains(LocalFlags::ICANON) {
            return None;
        }

        let mut unbuffered = original.clone();
        unbuffered
            .local_flags
            .remove(LocalFlags::ICANON | LocalFlags::ECHO | LocalFlags::ISIG);
        unbuffered.control_chars[SpecialCharacterIndices::VMIN as usize] = 1;
        unbuffered.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;

        let owned = fd.try_clone_to_owned().ok()?;
        // TCSAFLUSH drops anything typed before the prompt appeared, such as
        // the Enter that launched the command.
        termios::tcsetattr(fd, SetArg::TCSAFLUSH, &unbuffered).ok()?;

        Some(Self {
            fd: owned,
            original,
        })
    }
}

impl Drop for ChunkKeyTerminal {
    fn drop(&mut self) {
        use std::os::fd::AsFd;

        let _ = nix::sys::termios::tcsetattr(
            self.fd.as_fd(),
            nix::sys::termios::SetArg::TCSANOW,
            &self.original,
        );
    }
}


/// Result of advancing the nonblocking chunk pager.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ChunkPagerAction {
    None,
    Publish(ClipboardBuffer),
    Completed,
    Cancelled,
}

/// Interactive chunk pager whose clipboard writes are driven by the proxy's
/// authenticated IPC poll loop. Input received while a chunk is being
/// published is buffered until the publication acknowledgement arrives.
pub(crate) struct ChunkPager {
    original: Option<ClipboardBuffer>,
    chunks: Vec<String>,
    index: usize,
    publishing: bool,
    input: std::collections::VecDeque<u8>,
    escape_deadline: Option<std::time::Instant>,
    input_truncated: bool,
    _terminal: Option<ChunkKeyTerminal>,
}

impl ChunkPager {
    pub(crate) fn new(
        original: ClipboardBuffer,
        limit: usize,
        fd: std::os::fd::BorrowedFd<'_>,
    ) -> Result<Self, (ClipboardBuffer, String)> {
        let text = match std::str::from_utf8(original.as_bytes()) {
            Ok(text) => text,
            Err(_) => {
                return Err((
                    original,
                    "CVB: oversized capture is not valid UTF-8; cannot split it safely".into(),
                ));
            }
        };
        let chunks = match chunk_messages(text, limit) {
            Ok(chunks) if chunks.len() > 1 => chunks,
            Ok(_) => {
                return Err((
                    original,
                    "CVB: chunk pager was started for a capture that fits in one part".into(),
                ));
            }
            Err(error) => return Err((original, error)),
        };

        Ok(Self {
            original: Some(original),
            chunks,
            index: 0,
            publishing: true,
            input: std::collections::VecDeque::new(),
            escape_deadline: None,
            input_truncated: false,
            _terminal: ChunkKeyTerminal::enter_on(fd),
        })
    }

    pub(crate) fn first_chunk(&self) -> ClipboardBuffer {
        ClipboardBuffer::new(self.chunks[self.index].as_bytes().to_vec())
    }

    pub(crate) fn is_publishing(&self) -> bool {
        self.publishing
    }

    pub(crate) fn status_line(&self) -> String {
        chunk_status_line(self.index, self.chunks.len())
    }

    /// Bytes following the key that completed or cancelled the pager belong
    /// to the shell, just as they would after the old blocking pager returned.
    pub(crate) fn take_remaining_input(&mut self) -> Vec<u8> {
        self.input.drain(..).collect()
    }

    pub(crate) fn take_input_truncated(&mut self) -> bool {
        std::mem::take(&mut self.input_truncated)
    }


    /// Called only after the service acknowledges the current chunk.
    /// Returns the status line to display before processing buffered keys.
    pub(crate) fn mark_published(&mut self) -> String {
        self.publishing = false;
        chunk_status_line(self.index, self.chunks.len())
    }

    pub(crate) fn feed_input(
        &mut self,
        bytes: &[u8],
        now: std::time::Instant,
    ) -> ChunkPagerAction {
        if !bytes.is_empty() {
            let available = MAX_BUFFERED_CHUNK_INPUT.saturating_sub(self.input.len());
            if bytes.len() > available {
                self.input_truncated = true;
            }
            self.input
                .extend(bytes.iter().take(available).copied());
            if self.input.front() == Some(&0x1b) {
                self.escape_deadline = Some(now + std::time::Duration::from_millis(
                    ESCAPE_SEQUENCE_TIMEOUT_MS.into(),
                ));
            }
        }
        self.drive(now)
    }

    pub(crate) fn poll_timeout_ms(&self, now: std::time::Instant) -> Option<u16> {
        if self.publishing || self.escape_deadline.is_none() {
            return None;
        }
        let remaining = self
            .escape_deadline
            .unwrap()
            .saturating_duration_since(now);
        Some(remaining.as_millis().clamp(1, u16::MAX as u128) as u16)
    }

    pub(crate) fn expire_input(&mut self, now: std::time::Instant) -> ChunkPagerAction {
        self.drive(now)
    }

    /// Process input buffered while the previous chunk was in flight.
    pub(crate) fn process_buffered(&mut self, now: std::time::Instant) -> ChunkPagerAction {
        self.drive(now)
    }

    pub(crate) fn take_original(&mut self) -> Option<ClipboardBuffer> {
        self._terminal.take();
        self.publishing = false;
        self.original.take()
    }

    /// An uncertain disconnect ends the pager without replaying its current
    /// chunk. The original remains available through the session's repaste
    /// buffer, but is not automatically sent again.
    pub(crate) fn abort_uncertain(&mut self) {
        self._terminal.take();
        self.original.take();
        self.publishing = false;
        self.input.clear();
        self.escape_deadline = None;
    }

    fn drive(&mut self, now: std::time::Instant) -> ChunkPagerAction {
        if self.publishing {
            return ChunkPagerAction::None;
        }

        loop {
            let Some(key) = self.next_key(now) else {
                return ChunkPagerAction::None;
            };

            match navigate(self.index, self.chunks.len(), key) {
                ChunkMove::Ignore => {}
                ChunkMove::To(index) => {
                    self.index = index;
                    self.publishing = true;
                    return ChunkPagerAction::Publish(self.first_chunk());
                }
                ChunkMove::Done => {
                    self._terminal.take();
                    self.original.take();
                    return ChunkPagerAction::Completed;
                }
                ChunkMove::Cancel => {
                    self._terminal.take();
                    self.original.take();
                    return ChunkPagerAction::Cancelled;
                }
            }
        }
    }

    fn next_key(&mut self, now: std::time::Instant) -> Option<ChunkKey> {
        let first = *self.input.front()?;
        if first != 0x1b {
            self.input.pop_front();
            self.escape_deadline = None;
            return Some(decode_chunk_key(first, || None));
        }

        if self.escape_deadline.is_none() {
            self.escape_deadline = Some(
                now + std::time::Duration::from_millis(ESCAPE_SEQUENCE_TIMEOUT_MS.into()),
            );
        }
        let expired = self
            .escape_deadline
            .is_some_and(|deadline| now >= deadline);
        if self.input.len() == 1 {
            if expired {
                self.input.pop_front();
                self.escape_deadline = None;
                return Some(ChunkKey::Other);
            }
            return None;
        }

        let second = self.input[1];
        let sequence_len = if second == b'[' {
            let mut parameters = 0;
            let mut end = None;
            for (index, byte) in self.input.iter().enumerate().skip(2) {
                if (0x40..=0x7e).contains(byte) {
                    end = Some(index + 1);
                    break;
                }
                if (0x20..=0x3f).contains(byte) {
                    parameters += 1;
                    if parameters > 16 {
                        end = Some(index + 1);
                        break;
                    }
                } else {
                    end = Some(index + 1);
                    break;
                }
            }
            end
        } else if second == b'O' {
            (self.input.len() >= 3).then_some(3)
        } else {
            Some(2)
        };

        let Some(sequence_len) = sequence_len else {
            if expired {
                self.input.clear();
                self.escape_deadline = None;
                return Some(ChunkKey::Other);
            }
            return None;
        };

        let sequence: Vec<u8> = self.input.drain(..sequence_len).collect();
        self.escape_deadline = None;
        let mut rest = sequence[1..].iter().copied();
        Some(decode_chunk_key(0x1b, || rest.next()))
    }
}

fn copy_chunk_sequence(chunks: &[String]) -> Result<(), String> {
    use std::os::fd::AsFd;

    let stdin = std::io::stdin();
    let _terminal = ChunkKeyTerminal::enter_on(stdin.as_fd());

    copy_chunk_sequence_with(chunks, copy_to_clipboard, || {
        let first = read_stdin_byte()?;
        Ok(decode_chunk_key(first, || {
            read_stdin_byte_within(ESCAPE_SEQUENCE_TIMEOUT_MS)
        }))
    })
}

pub(crate) fn clear_chunk_status() -> Result<(), String> {
    eprint!("\r\x1b[2K");
    std::io::stderr()
        .flush()
        .map_err(|error| format!("CVB: unable to clear chunk status: {error}"))
}

fn copy_chunk_sequence_with<C, R>(chunks: &[String], copy: C, read_key: R) -> Result<(), String>
where
    C: FnMut(&ClipboardBuffer) -> Result<(), String>,
    R: FnMut() -> Result<ChunkKey, String>,
{
    copy_chunk_sequence_with_outcome(chunks, copy, read_key).map(|_| ())
}

fn copy_chunk_sequence_with_outcome<C, R>(
    chunks: &[String],
    mut copy: C,
    mut read_key: R,
) -> Result<ChunkSequenceOutcome, String>
where
    C: FnMut(&ClipboardBuffer) -> Result<(), String>,
    R: FnMut() -> Result<ChunkKey, String>,
{
    let total = chunks.len();
    let mut index = 0;

    if total == 0 {
        return Ok(ChunkSequenceOutcome::Completed);
    }

    loop {
        copy(&ClipboardBuffer::new(chunks[index].as_bytes().to_vec()))?;

        eprint!("\r\x1b[2K{}", chunk_status_line(index, total));
        std::io::stderr()
            .flush()
            .map_err(|error| format!("CVB: unable to update chunk status: {error}"))?;

        let movement = loop {
            match navigate(index, total, read_key()?) {
                ChunkMove::Ignore => {}
                other => break other,
            }
        };

        match movement {
            ChunkMove::To(target) => index = target,
            ChunkMove::Done => {
                clear_chunk_status()?;
                return Ok(ChunkSequenceOutcome::Completed);
            }
            ChunkMove::Cancel => {
                clear_chunk_status()?;
                return Ok(ChunkSequenceOutcome::Cancelled);
            }
            ChunkMove::Ignore => unreachable!("ignored keys are consumed above"),
        }
    }
}

impl ClipboardBuffer {
    pub(crate) fn new(contents: impl Into<Vec<u8>>) -> Self {
        Self {
            contents: contents.into(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.contents.len()
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.contents
    }
}

/// In-memory association between the last successful publication and the
/// text it displaced. A failed publication must not change the association.
#[derive(Default)]
pub(crate) struct RecoveryState {
    published: Option<Vec<u8>>,
    displaced: Option<Vec<u8>>,
    suppressed: Option<Vec<u8>>,
}

impl RecoveryState {
    fn publish(
        &mut self,
        buffer: &ClipboardBuffer,
        snapshot: impl FnOnce() -> Result<Vec<u8>, String>,
        copy: impl FnOnce(&ClipboardBuffer) -> Result<(), String>,
    ) -> Result<(), String> {
        let previous = snapshot().ok();
        let still_ours = previous
            .as_ref()
            .zip(self.published.as_ref())
            .is_some_and(|(current, published)| current == published);

        copy(buffer)?;

        if !still_ours {
            self.displaced = previous.filter(|bytes| !bytes.is_empty());
        }
        self.published = Some(buffer.as_bytes().to_vec());
        Ok(())
    }
}

static RECOVERY: std::sync::Mutex<RecoveryState> = std::sync::Mutex::new(RecoveryState {
    published: None,
    displaced: None,
    suppressed: None,
});

fn restore_displaced_if_ours(state: &mut RecoveryState) {
    match snapshot_clipboard() {
        Ok(current) if state.published.as_deref() == Some(current.as_slice()) => {
            if let Some(displaced) = state.displaced.take() {
                if write_clipboard(&ClipboardBuffer::new(displaced.clone())).is_err() {
                    state.displaced = Some(displaced);
                }
            }
        }
        Ok(_) => state.displaced = None,
        // A transient read failure is not evidence that the clipboard changed.
        // Retain the displaced offer so a later paste can retry recovery.
        Err(_) => {}
    }
    state.suppressed = state.published.clone();
}

/// Returns true when the complete pasted body is a report published by CVB.
/// The report is suppressed even if restoring the displaced offer fails.
pub(crate) fn report_prefix_matches(body: &[u8]) -> bool {
    if body.is_empty() {
        return false;
    }
    let end_marker = b"\x1b[201~";
    let body = (0..end_marker.len())
        .rev()
        .find(|&n| n > 0 && body.ends_with(&end_marker[..n]))
        .map_or(body, |n| &body[..body.len() - n]);
    RECOVERY
        .lock()
        .ok()
        .and_then(|state| {
            state.published.as_ref().map(|report| {
                let normalized = report.strip_suffix(b"\n").unwrap_or(report);
                (body.len() <= report.len() && report.starts_with(body))
                    || (body.len() <= normalized.len() && normalized.starts_with(body))
            })
        })
        .unwrap_or(false)
}

pub(crate) fn restore_displaced_clipboard() {
    if let Ok(mut state) = RECOVERY.lock() {
        restore_displaced_if_ours(&mut state);
    }
}

pub(crate) fn intercept_report_paste(body: &[u8]) -> bool {
    let Ok(mut state) = RECOVERY.lock() else {
        return false;
    };
    let matches = |candidate: &[u8], expected: &[u8]| {
        candidate == expected
            || candidate.strip_suffix(b"\r\n")
                == Some(expected.strip_suffix(b"\n").unwrap_or(expected))
            || candidate.strip_suffix(b"\n")
                == Some(expected.strip_suffix(b"\n").unwrap_or(expected))
    };
    let is_report = state
        .published
        .as_deref()
        .is_some_and(|report| matches(body, report))
        || state
            .suppressed
            .as_deref()
            .is_some_and(|report| matches(body, report));
    if !is_report {
        return false;
    }

    restore_displaced_if_ours(&mut state);
    true
}

pub(crate) fn copy_to_clipboard(buffer: &ClipboardBuffer) -> Result<(), String> {
    let mut recovery = RECOVERY
        .lock()
        .map_err(|_| "CVB: clipboard recovery state unavailable".to_string())?;
    recovery.publish(buffer, snapshot_clipboard, write_clipboard)
}

fn write_clipboard(buffer: &ClipboardBuffer) -> Result<(), String> {
    let mut child = std::process::Command::new("wl-copy")
        .arg("--type")
        .arg("text/plain")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("CVB: unable to start wl-copy: {error}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(buffer.as_bytes())
            .map_err(|error| format!("CVB: unable to write to wl-copy: {error}"))?;
    }

    let status = child
        .wait()
        .map_err(|error| format!("CVB: unable to wait for wl-copy: {error}"))?;

    if !status.success() {
        return Err(format!("CVB: wl-copy exited with status {status}"));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ClipboardBuffer;

    #[test]
    fn report_paste_is_suppressed_and_displaced_clipboard_restored_once() {
        let mut state = super::RecoveryState::default();
        let report = ClipboardBuffer::new(b"CVB report\n".to_vec());
        state
            .publish(&report, || Ok(b"echo intended\n".to_vec()), |_| Ok(()))
            .unwrap();
        assert_eq!(
            state.displaced.as_deref(),
            Some(b"echo intended\n".as_slice())
        );
        state.suppressed = state.published.clone();
        let is_report = |body: &[u8]| {
            state.published.as_deref().is_some_and(|published| {
                body == published
                    || body.strip_suffix(b"\r\n")
                        == Some(published.strip_suffix(b"\n").unwrap_or(published))
            }) || state
                .suppressed
                .as_deref()
                .is_some_and(|published| body == published)
        };
        assert!(is_report(b"CVB report\n"));
        assert!(!is_report(b"echo intended\n"));
        assert_eq!(
            state.displaced.take().as_deref(),
            Some(b"echo intended\n".as_slice())
        );
        assert!(state.displaced.is_none());
        assert!(is_report(b"CVB report\n"));
    }

    #[test]
    fn recovery_tracks_successful_publications_and_external_changes() {
        let mut state = super::RecoveryState::default();
        let first = ClipboardBuffer::new(b"report one".to_vec());
        let second = ClipboardBuffer::new(b"report two".to_vec());
        state
            .publish(&first, || Ok(b"command".to_vec()), |_| Ok(()))
            .unwrap();
        state
            .publish(&second, || Ok(b"report one".to_vec()), |_| Ok(()))
            .unwrap();
        assert_eq!(state.displaced.as_deref(), Some(b"command".as_slice()));
        assert_eq!(state.published.as_deref(), Some(b"report two".as_slice()));

        assert!(
            state
                .publish(
                    &first,
                    || Ok(b"new command".to_vec()),
                    |_| Err("failed".into()),
                )
                .is_err()
        );
        assert_eq!(state.displaced.as_deref(), Some(b"command".as_slice()));
        assert_eq!(state.published.as_deref(), Some(b"report two".as_slice()));

        state
            .publish(&first, || Ok(b"new command".to_vec()), |_| Ok(()))
            .unwrap();
        assert_eq!(state.displaced.as_deref(), Some(b"new command".as_slice()));
        state
            .publish(&second, || Err("unavailable".into()), |_| Ok(()))
            .unwrap();
        assert!(state.displaced.is_none());
        assert_eq!(state.published.as_deref(), Some(b"report two".as_slice()));
    }

    #[test]
    fn snapshot_preserves_bytes_and_rejects_failed_offers() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let root = temporary_limit_path("snapshot");
        let dir = root.parent().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        let script = dir.join("wl-paste");
        let run = |body: &str, limit, timeout| {
            std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            super::snapshot_clipboard_with(script.to_str().unwrap(), limit, timeout)
        };
        let wait = Duration::from_secs(2);
        assert_eq!(run("printf ' a\\n\\n'", 16, wait).unwrap(), b" a\n\n");
        assert_eq!(run("exit 0", 16, wait).unwrap(), b"");
        assert!(run("printf partial; exit 1", 16, wait).is_err());
        assert!(run("printf 12345", 4, wait).is_err());
        assert!(run("exec sleep 10", 16, Duration::from_millis(50)).is_err());
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    fn temporary_limit_path(label: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();

        std::env::temp_dir()
            .join(format!("cvb-limit-{label}-{}-{nonce}", std::process::id()))
            .join("cvb")
            .join("limit")
    }

    #[test]
    fn limit_config_initializes_default_with_newline() {
        let path = temporary_limit_path("init");
        let root = path.parent().unwrap().parent().unwrap().to_path_buf();

        assert_eq!(super::load_copy_limit(&path), 9_750);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "9750\n");

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn limit_config_reads_custom_value() {
        let path = temporary_limit_path("custom");
        let root = path.parent().unwrap().parent().unwrap().to_path_buf();

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "4321\n").unwrap();

        assert_eq!(super::load_copy_limit(&path), 4_321);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn limit_config_invalid_value_uses_default() {
        let path = temporary_limit_path("invalid");
        let root = path.parent().unwrap().parent().unwrap().to_path_buf();

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not-a-number\n").unwrap();

        assert_eq!(super::load_copy_limit(&path), 9_750);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn chunk_messages_leave_small_input_unchanged() {
        let input = "hello 🦀\nworld";
        let chunks = super::chunk_messages(input, 100).unwrap();

        assert_eq!(chunks, vec![input]);
    }

    #[test]
    fn chunk_messages_reconstruct_original_text_exactly() {
        let input = "line one with spaces\né 🧑‍💻\n".repeat(200);
        let chunks = super::chunk_messages(&input, 300).unwrap();
        let total = chunks.len();

        assert!(total > 1);

        let mut reconstructed = String::new();

        for (index, chunk) in chunks.iter().enumerate() {
            let number = index + 1;
            let final_part = number == total;

            assert!(
                chunk.chars().count() <= 300,
                "part {number}/{total} exceeds the configured character limit"
            );

            let (header, payload) = chunk
                .split_once("---\n")
                .unwrap_or_else(|| panic!("part {number}/{total} has no framing separator"));

            assert!(
                header.starts_with(&format!("Message part {number} of {total} ")),
                "part {number}/{total} has incorrect numbering"
            );

            if final_part {
                assert!(header.contains("this is the final part"));
                assert!(header.contains("respond to the complete request"));
                assert!(!header.contains("more parts are coming"));
            } else {
                assert!(header.contains("more parts are coming"));
                assert!(header.contains("wait for the remaining parts"));
                assert!(!header.contains("this is the final part"));
            }

            reconstructed.push_str(payload);
        }

        assert_eq!(
            reconstructed.as_bytes(),
            input.as_bytes(),
            "reassembling the payloads must reproduce the original bytes exactly"
        );
    }

    #[test]
    fn chunk_messages_preserve_edge_case_payloads_exactly() {
        let inputs = [
            "é🧑‍💻漢字".repeat(500),
            "\n\n\nline\n\n".repeat(100),
            "   leading and trailing spaces   \n".repeat(100),
            "x".repeat(2_000),
            "line one\nline two\n".repeat(200),
        ];

        for input in inputs {
            let chunks = super::chunk_messages(&input, 300).unwrap();
            assert!(chunks.len() > 1);

            let reconstructed = chunks
                .iter()
                .map(|chunk| {
                    chunk
                        .split_once("---\n")
                        .expect("chunk must contain framing separator")
                        .1
                })
                .collect::<String>();

            assert_eq!(
                reconstructed.as_bytes(),
                input.as_bytes(),
                "chunk reconstruction changed the original payload"
            );

            assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 300));
        }
    }

    #[test]
    fn chunk_messages_prefer_newline_boundaries() {
        let input = format!("{}\n{}", "a".repeat(40), "b".repeat(600));
        let chunks = super::chunk_messages(&input, 300).unwrap();

        assert!(chunks.len() > 1);
        let first_payload = chunks[0].split_once("---\n").unwrap().1;
        assert!(first_payload.ends_with("\n"));
    }

    #[test]
    fn chunk_messages_prefer_spaces_when_no_newline_fits() {
        let input = format!("{} {}", "a".repeat(40), "b".repeat(600));
        let chunks = super::chunk_messages(&input, 300).unwrap();

        assert!(chunks.len() > 1);
        let first_payload = chunks[0].split_once("---\n").unwrap().1;
        assert!(first_payload.ends_with(' '));
    }

    #[test]
    fn chunk_messages_reject_limits_too_small_for_framing() {
        let error = super::chunk_messages(&"x".repeat(100), 10).unwrap_err();

        assert!(error.contains("framing"));
    }

    #[test]
    fn buffer_owns_exact_bytes() {
        let contents = vec![0x00, 0x41, 0xFF];
        let buffer = ClipboardBuffer::new(contents.clone());

        assert_eq!(buffer.as_bytes(), contents.as_slice());
        assert_eq!(buffer.len(), contents.len());
    }

    #[test]
    fn buffer_length_counts_utf8_bytes() {
        let buffer = ClipboardBuffer::new("é".as_bytes().to_vec());

        assert_eq!(buffer.len(), 2);
        assert_eq!(buffer.as_bytes(), "é".as_bytes());
    }

    #[test]
    fn chunk_sequence_copies_every_part_and_reconstructs_original() {
        let input = "Unicode 🦀 and whitespace\n\n".repeat(100);
        let chunks = super::chunk_messages(&input, 300).unwrap();
        let expected_chunks = chunks.clone();
        let mut copied = Vec::<Vec<u8>>::new();
        let mut keys = vec![super::ChunkKey::Space; chunks.len()].into_iter();

        super::copy_chunk_sequence_with(
            &chunks,
            |buffer| {
                copied.push(buffer.as_bytes().to_vec());
                Ok(())
            },
            || {
                Ok(keys
                    .next()
                    .expect("a key should advance each part and finish the last"))
            },
        )
        .unwrap();

        assert_eq!(
            copied,
            expected_chunks
                .iter()
                .map(|chunk| chunk.as_bytes().to_vec())
                .collect::<Vec<_>>(),
            "the clipboard must receive every framed chunk in order"
        );

        let reconstructed = copied
            .iter()
            .map(|chunk| {
                std::str::from_utf8(chunk)
                    .unwrap()
                    .split_once("---\n")
                    .expect("each copied chunk must have a framing separator")
                    .1
            })
            .collect::<String>();

        assert_eq!(reconstructed.as_bytes(), input.as_bytes());
        assert_eq!(keys.next(), None);
    }

    #[test]
    fn chunk_sequence_cancellation_stops_after_current_part() {
        let raw_key = 0x03;
        let cancel_key = super::decode_chunk_key(raw_key, || None);
        assert_eq!(cancel_key, super::ChunkKey::Cancel);
        let chunks = vec![
            "first framed chunk".to_string(),
            "second framed chunk".to_string(),
            "third framed chunk".to_string(),
        ];
        let mut copied = Vec::<Vec<u8>>::new();

        super::copy_chunk_sequence_with(
            &chunks,
            |buffer| {
                copied.push(buffer.as_bytes().to_vec());
                Ok(())
            },
            || Ok(cancel_key),
        )
        .unwrap();

        assert_eq!(
            copied,
            vec![chunks[0].as_bytes().to_vec()],
            "cancel key {cancel_key:?} must prevent later chunks from being copied"
        );
    }

    #[test]
    fn chunk_sequence_ignores_unrecognized_keys() {
        let chunks = vec![
            "first framed chunk".to_string(),
            "second framed chunk".to_string(),
            "third framed chunk".to_string(),
        ];
        let mut copied = Vec::<Vec<u8>>::new();
        let mut keys = (*b"x\n !  ")
            .into_iter()
            .map(|key| super::decode_chunk_key(key, || None));

        super::copy_chunk_sequence_with(
            &chunks,
            |buffer| {
                copied.push(buffer.as_bytes().to_vec());
                Ok(())
            },
            || Ok(keys.next().expect("expected scripted control key")),
        )
        .unwrap();

        assert_eq!(
            copied,
            chunks
                .iter()
                .map(|chunk| chunk.as_bytes().to_vec())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn chunk_sequence_propagates_key_read_failure_without_advancing() {
        let chunks = vec![
            "first framed chunk".to_string(),
            "second framed chunk".to_string(),
        ];
        let mut copy_attempts = 0;

        let result = super::copy_chunk_sequence_with(
            &chunks,
            |_| {
                copy_attempts += 1;
                Ok(())
            },
            || Err("simulated key read failure".to_string()),
        );

        assert_eq!(result.unwrap_err(), "simulated key read failure");
        assert_eq!(copy_attempts, 1);
    }

    fn key_from(bytes: &[u8]) -> super::ChunkKey {
        let mut rest = bytes[1..].iter().copied();
        super::decode_chunk_key(bytes[0], || rest.next())
    }

    #[test]
    fn decoder_distinguishes_quit_from_interrupt() {
        assert_eq!(key_from(b"q"), super::ChunkKey::Quit);
        assert_eq!(key_from(b"Q"), super::ChunkKey::Quit);
        assert_eq!(key_from(&[0x03]), super::ChunkKey::Cancel);
    }

    #[test]
    fn decoder_recognizes_arrow_keys_in_both_cursor_modes() {
        assert_eq!(key_from(b"\x1b[C"), super::ChunkKey::Right);
        assert_eq!(key_from(b"\x1b[D"), super::ChunkKey::Left);
        assert_eq!(key_from(b"\x1bOC"), super::ChunkKey::Right);
        assert_eq!(key_from(b"\x1bOD"), super::ChunkKey::Left);
        assert_eq!(key_from(b" "), super::ChunkKey::Space);
    }

    #[test]
    fn decoder_treats_lone_escape_and_other_sequences_as_other() {
        assert_eq!(key_from(b"\x1b"), super::ChunkKey::Other);
        assert_eq!(key_from(b"\x1b[A"), super::ChunkKey::Other);
        assert_eq!(key_from(b"\x1b[B"), super::ChunkKey::Other);
        assert_eq!(key_from(b"\x1b[1;5C"), super::ChunkKey::Other);
        assert_eq!(key_from(b"\x1b[3~"), super::ChunkKey::Other);
    }

    #[test]
    fn decoder_consumes_whole_unrecognized_sequences() {
        // Ctrl+Right is ESC [ 1 ; 5 C; the trailing bytes must not remain.
        let bytes = b"\x1b[1;5C q";
        let mut rest = bytes[1..].iter().copied();
        let key = super::decode_chunk_key(bytes[0], || rest.next());
        assert_eq!(key, super::ChunkKey::Other);
        assert_eq!(rest.collect::<Vec<_>>(), b" q");
    }

    #[test]
    fn pager_quit_before_final_chunk_is_cancelled() {
        let chunks = vec![
            "first".to_string(),
            "second".to_string(),
            "third".to_string(),
        ];
        let mut copied = Vec::new();

        let outcome = super::copy_chunk_sequence_with_outcome(
            &chunks,
            |buffer| {
                copied.push(buffer.as_bytes().to_vec());
                Ok(())
            },
            || Ok(super::ChunkKey::Quit),
        )
        .unwrap();

        assert_eq!(outcome, super::ChunkSequenceOutcome::Cancelled);
        assert_eq!(copied, vec![b"first".to_vec()]);
    }

    #[test]
    fn pager_quit_on_final_chunk_is_completed() {
        let chunks = vec![
            "first".to_string(),
            "second".to_string(),
            "third".to_string(),
        ];
        let mut copied = Vec::new();
        let mut keys = [
            super::ChunkKey::Space,
            super::ChunkKey::Space,
            super::ChunkKey::Quit,
        ]
        .into_iter();

        let outcome = super::copy_chunk_sequence_with_outcome(
            &chunks,
            |buffer| {
                copied.push(buffer.as_bytes().to_vec());
                Ok(())
            },
            || Ok(keys.next().expect("expected scripted key")),
        )
        .unwrap();

        assert_eq!(outcome, super::ChunkSequenceOutcome::Completed);
        assert_eq!(
            copied,
            chunks
                .iter()
                .map(|chunk| chunk.as_bytes().to_vec())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn pager_space_on_final_chunk_is_completed() {
        let chunks = vec!["first".to_string(), "second".to_string()];
        let mut keys = [super::ChunkKey::Space, super::ChunkKey::Space].into_iter();

        let outcome = super::copy_chunk_sequence_with_outcome(
            &chunks,
            |_| Ok(()),
            || Ok(keys.next().expect("expected scripted key")),
        )
        .unwrap();

        assert_eq!(outcome, super::ChunkSequenceOutcome::Completed);
    }

    #[test]
    fn pager_interrupt_on_final_chunk_is_cancelled() {
        let chunks = vec!["first".to_string(), "second".to_string()];
        let mut keys = [super::ChunkKey::Space, super::ChunkKey::Cancel].into_iter();

        let outcome = super::copy_chunk_sequence_with_outcome(
            &chunks,
            |_| Ok(()),
            || Ok(keys.next().expect("expected scripted key")),
        )
        .unwrap();

        assert_eq!(outcome, super::ChunkSequenceOutcome::Cancelled);
    }

    #[test]
    fn navigate_moves_within_bounds() {
        use super::{ChunkKey as K, ChunkMove as M, navigate};

        assert_eq!(navigate(0, 4, K::Space), M::To(1));
        assert_eq!(navigate(0, 4, K::Right), M::To(1));
        assert_eq!(navigate(2, 4, K::Left), M::To(1));
        assert_eq!(
            navigate(0, 4, K::Left),
            M::To(0),
            "left on first part re-copies it"
        );
        assert_eq!(
            navigate(3, 4, K::Right),
            M::Ignore,
            "right clamps on the last part"
        );
        assert_eq!(
            navigate(3, 4, K::Space),
            M::Done,
            "space finishes on the last part"
        );
        assert_eq!(navigate(1, 4, K::Cancel), M::Cancel);
        assert_eq!(navigate(1, 4, K::Other), M::Ignore);
    }

    #[test]
    fn chunk_sequence_left_recopies_previous_part_after_accidental_space() {
        let chunks = vec![
            "first framed chunk".to_string(),
            "second framed chunk".to_string(),
            "third framed chunk".to_string(),
        ];
        let mut copied = Vec::<Vec<u8>>::new();
        let mut keys = [
            super::ChunkKey::Space, // -> part 2
            super::ChunkKey::Space, // -> part 3 (user did not paste part 2)
            super::ChunkKey::Left,  // -> part 2 again
            super::ChunkKey::Right, // -> part 3 again
            super::ChunkKey::Right, // clamped, ignored
            super::ChunkKey::Space, // finish
        ]
        .into_iter();

        super::copy_chunk_sequence_with(
            &chunks,
            |buffer| {
                copied.push(buffer.as_bytes().to_vec());
                Ok(())
            },
            || Ok(keys.next().expect("expected scripted key")),
        )
        .unwrap();

        let order: Vec<&str> = copied
            .iter()
            .map(|bytes| std::str::from_utf8(bytes).unwrap())
            .collect();
        assert_eq!(
            order,
            [
                "first framed chunk",
                "second framed chunk",
                "third framed chunk",
                "second framed chunk",
                "third framed chunk",
            ]
        );
        assert_eq!(keys.next(), None);
    }

    #[test]
    fn progress_bar_marks_done_current_and_pending_parts() {
        assert_eq!(super::progress_bar(0, 8), "O-------");
        assert_eq!(super::progress_bar(2, 8), "==O-----");
        assert_eq!(super::progress_bar(7, 8), "=======O");
    }

    #[test]
    fn progress_bar_scales_to_a_bounded_width() {
        let bar = super::progress_bar(50, 100);
        assert_eq!(bar.chars().count(), super::PROGRESS_BAR_MAX_CELLS);
        assert_eq!(bar.chars().filter(|c| *c == 'O').count(), 1);
        assert!(bar.starts_with('='));
        assert!(bar.ends_with('-'));
        assert!(super::progress_bar(99, 100).ends_with('O'));
    }

    #[test]
    fn status_line_shows_position_and_hints() {
        let middle = super::chunk_status_line(2, 8);
        assert!(middle.starts_with("[==O-----](3/8)"));
        assert!(middle.contains("Space next"));

        let last = super::chunk_status_line(7, 8);
        assert!(last.starts_with("[=======O](8/8)"));
        assert!(last.contains("back"));
    }

    #[test]
    fn chunk_key_terminal_disables_line_buffering_and_restores_it() {
        use nix::sys::termios::{self, LocalFlags};
        use std::os::fd::AsFd;

        let pty = nix::pty::openpty(None, None).unwrap();
        let slave = pty.slave;

        let before = termios::tcgetattr(slave.as_fd()).unwrap();
        assert!(before.local_flags.contains(LocalFlags::ICANON));
        assert!(before.local_flags.contains(LocalFlags::ECHO));

        {
            let guard = super::ChunkKeyTerminal::enter_on(slave.as_fd())
                .expect("a cooked terminal must be switched");
            let during = termios::tcgetattr(slave.as_fd()).unwrap();
            assert!(!during.local_flags.contains(LocalFlags::ICANON));
            assert!(!during.local_flags.contains(LocalFlags::ECHO));
            assert!(!during.local_flags.contains(LocalFlags::ISIG));

            // An already non-canonical terminal (CVB's own raw pty wrapper)
            // must be left alone.
            assert!(super::ChunkKeyTerminal::enter_on(slave.as_fd()).is_none());
            drop(guard);
        }

        let after = termios::tcgetattr(slave.as_fd()).unwrap();
        assert_eq!(after.local_flags, before.local_flags);
    }

    #[test]
    fn process_with_outcome_reports_direct_copy_as_completed() {
        let buffer = ClipboardBuffer::new(b"hello".to_vec());
        let mut copied = Vec::new();

        let outcome = super::process_with_outcome_using(
            &buffer,
            100,
            |buffer| {
                copied.push(buffer.as_bytes().to_vec());
                Ok(())
            },
            |_| panic!("small input must not invoke the chunk sequence"),
        )
        .unwrap();

        assert_eq!(outcome, super::ChunkSequenceOutcome::Completed);
        assert_eq!(copied, vec![b"hello".to_vec()]);
    }

    #[test]
    fn process_with_outcome_preserves_chunk_cancellation() {
        let buffer = ClipboardBuffer::new("x".repeat(1_000).into_bytes());
        let mut sequence_calls = 0;

        let outcome = super::process_with_outcome_using(
            &buffer,
            300,
            |_| panic!("oversized input must use the chunk sequence"),
            |_| {
                sequence_calls += 1;
                Ok(super::ChunkSequenceOutcome::Cancelled)
            },
        )
        .unwrap();

        assert_eq!(outcome, super::ChunkSequenceOutcome::Cancelled);
        assert_eq!(sequence_calls, 1);
    }

    #[test]
    fn process_copies_small_valid_text_unchanged() {
        let buffer = ClipboardBuffer::new(b"hello".to_vec());
        let mut copied = Vec::new();
        let mut sequence_calls = 0;

        super::process_with(
            &buffer,
            100,
            |buffer| {
                copied.push(buffer.as_bytes().to_vec());
                Ok(())
            },
            |_| {
                sequence_calls += 1;
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(copied, vec![b"hello".to_vec()]);
        assert_eq!(sequence_calls, 0);
    }

    #[test]
    fn process_sends_oversized_valid_text_to_chunk_sequence() {
        let input = "x".repeat(1_000);
        let buffer = ClipboardBuffer::new(input.as_bytes().to_vec());
        let mut copied = Vec::new();
        let mut received_chunks = Vec::new();

        super::process_with(
            &buffer,
            300,
            |buffer| {
                copied.push(buffer.as_bytes().to_vec());
                Ok(())
            },
            |chunks| {
                received_chunks = chunks.to_vec();
                Ok(())
            },
        )
        .unwrap();

        assert!(copied.is_empty());
        assert!(received_chunks.len() > 1);

        let reconstructed = received_chunks
            .iter()
            .map(|chunk| {
                chunk
                    .split_once("---\n")
                    .expect("each chunk must contain its framing separator")
                    .1
            })
            .collect::<String>();

        assert_eq!(reconstructed.as_bytes(), input.as_bytes());
    }

    #[test]
    fn process_copies_small_invalid_utf8_unchanged() {
        let bytes = vec![0xff, 0x00, 0x41];
        let buffer = ClipboardBuffer::new(bytes.clone());
        let mut copied = Vec::new();
        let mut sequence_calls = 0;

        super::process_with(
            &buffer,
            10,
            |buffer| {
                copied.push(buffer.as_bytes().to_vec());
                Ok(())
            },
            |_| {
                sequence_calls += 1;
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(copied, vec![bytes]);
        assert_eq!(sequence_calls, 0);
    }

    #[test]
    fn process_rejects_oversized_invalid_utf8_without_copying() {
        let buffer = ClipboardBuffer::new(vec![0xff; 10]);
        let mut copy_calls = 0;
        let mut sequence_calls = 0;

        let result = super::process_with(
            &buffer,
            10,
            |_| {
                copy_calls += 1;
                Ok(())
            },
            |_| {
                sequence_calls += 1;
                Ok(())
            },
        );

        assert_eq!(
            result.unwrap_err(),
            "CVB: oversized capture is not valid UTF-8; cannot split it safely"
        );
        assert_eq!(copy_calls, 0);
        assert_eq!(sequence_calls, 0);
    }

    #[test]
    fn process_propagates_direct_copy_failure() {
        let buffer = ClipboardBuffer::new(b"hello".to_vec());
        let mut sequence_calls = 0;

        let result = super::process_with(
            &buffer,
            100,
            |_| Err("simulated direct-copy failure".to_string()),
            |_| {
                sequence_calls += 1;
                Ok(())
            },
        );

        assert_eq!(result.unwrap_err(), "simulated direct-copy failure");
        assert_eq!(sequence_calls, 0);
    }

    #[test]
    fn process_propagates_chunk_sequence_failure() {
        let buffer = ClipboardBuffer::new("x".repeat(1_000).into_bytes());
        let mut copy_calls = 0;
        let mut sequence_calls = 0;

        let result = super::process_with(
            &buffer,
            300,
            |_| {
                copy_calls += 1;
                Ok(())
            },
            |_| {
                sequence_calls += 1;
                Err("simulated chunk-sequence failure".to_string())
            },
        );

        assert_eq!(result.unwrap_err(), "simulated chunk-sequence failure");
        assert_eq!(copy_calls, 0);
        assert_eq!(sequence_calls, 1);
    }

    #[test]
    fn chunk_sequence_propagates_copy_failure_without_advancing() {
        let chunks = vec![
            "first framed chunk".to_string(),
            "second framed chunk".to_string(),
        ];
        let mut copy_attempts = 0;
        let mut key_reads = 0;

        let result = super::copy_chunk_sequence_with(
            &chunks,
            |_| {
                copy_attempts += 1;
                Err("simulated clipboard failure".to_string())
            },
            || {
                key_reads += 1;
                Ok(super::ChunkKey::Space)
            },
        );

        assert_eq!(result.unwrap_err(), "simulated clipboard failure");
        assert_eq!(copy_attempts, 1);
        assert_eq!(key_reads, 0);
    }

    fn async_pager() -> (super::ChunkPager, std::os::unix::net::UnixStream) {
        use std::os::fd::AsFd;

        let (terminal, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let original = super::ClipboardBuffer::new("capture ".repeat(2_000).into_bytes());
        let pager = super::ChunkPager::new(original, 600, terminal.as_fd()).unwrap();
        (pager, terminal)
    }

    #[test]
    fn async_pager_waits_for_publication_ack_before_accepting_navigation() {
        let (mut pager, _terminal) = async_pager();
        let first = pager.first_chunk();
        assert!(String::from_utf8(first.as_bytes().to_vec())
            .unwrap()
            .starts_with("Message part 1 of"));
        assert!(pager.is_publishing());

        assert_eq!(
            pager.feed_input(b" ", std::time::Instant::now()),
            super::ChunkPagerAction::None,
            "keys typed before publication acknowledgement must be buffered"
        );
        assert!(pager.is_publishing());

        let status = pager.mark_published();
        assert!(status.contains("(1/"));
        assert!(matches!(
            pager.process_buffered(std::time::Instant::now()),
            super::ChunkPagerAction::Publish(_)
        ));
        assert!(pager.is_publishing());
    }

    #[test]
    fn async_pager_preserves_space_and_arrow_navigation() {
        let (mut pager, _terminal) = async_pager();
        pager.mark_published();

        let second = pager.feed_input(b"\x1b[C", std::time::Instant::now());
        let super::ChunkPagerAction::Publish(second) = second else {
            panic!("right arrow should publish the next part");
        };
        assert!(String::from_utf8(second.as_bytes().to_vec())
            .unwrap()
            .starts_with("Message part 2 of"));

        pager.mark_published();
        let first = pager.feed_input(b"\x1b[D", std::time::Instant::now());
        let super::ChunkPagerAction::Publish(first) = first else {
            panic!("left arrow should republish the previous part");
        };
        assert!(String::from_utf8(first.as_bytes().to_vec())
            .unwrap()
            .starts_with("Message part 1 of"));

        pager.mark_published();
        assert!(matches!(
            pager.feed_input(b" ", std::time::Instant::now()),
            super::ChunkPagerAction::Publish(_)
        ));
    }

    #[test]
    fn async_pager_buffers_multiple_keys_until_each_acknowledgement() {
        let (mut pager, _terminal) = async_pager();
        pager.mark_published();

        assert!(matches!(
            pager.feed_input(b"  ", std::time::Instant::now()),
            super::ChunkPagerAction::Publish(_)
        ));
        pager.mark_published();
        assert!(matches!(
            pager.process_buffered(std::time::Instant::now()),
            super::ChunkPagerAction::Publish(_)
        ));
        pager.mark_published();
        assert!(matches!(
            pager.process_buffered(std::time::Instant::now()),
            super::ChunkPagerAction::Publish(_)
        ));
    }

    #[test]
    fn async_pager_returns_keys_after_the_exit_key_to_the_shell() {
        let (mut pager, _terminal) = async_pager();
        pager.mark_published();

        assert_eq!(
            pager.feed_input(b"qtyped", std::time::Instant::now()),
            super::ChunkPagerAction::Cancelled
        );
        assert_eq!(pager.take_remaining_input(), b"typed".to_vec());
    }

    #[test]
    fn async_pager_bounds_input_buffer_while_publication_is_pending() {
        let (mut pager, _terminal) = async_pager();
        let input = vec![b'x'; 64 * 1024 + 10];

        assert_eq!(
            pager.feed_input(&input, std::time::Instant::now()),
            super::ChunkPagerAction::None
        );
        assert!(pager.take_input_truncated());
        assert_eq!(pager.take_remaining_input().len(), 64 * 1024);
    }

    #[test]
    fn async_pager_keeps_quit_and_ctrl_c_semantics() {
        let (mut pager, _terminal) = async_pager();
        pager.mark_published();
        assert_eq!(
            pager.feed_input(b"q", std::time::Instant::now()),
            super::ChunkPagerAction::Cancelled
        );

        let (mut pager, _terminal) = async_pager();
        pager.mark_published();
        assert_eq!(
            pager.feed_input(&[0x03], std::time::Instant::now()),
            super::ChunkPagerAction::Cancelled
        );
    }

    #[test]
    fn async_pager_completes_only_on_space_or_quit_at_final_part() {
        let (mut pager, _terminal) = async_pager();
        loop {
            pager.mark_published();
            match pager.feed_input(b" ", std::time::Instant::now()) {
                super::ChunkPagerAction::Publish(_) => {}
                super::ChunkPagerAction::Completed => break,
                other => panic!("unexpected pager action: {other:?}"),
            }
        }

        let (mut pager, _terminal) = async_pager();
        while pager.index + 1 < pager.chunks.len() {
            pager.mark_published();
            assert!(matches!(
                pager.feed_input(b" ", std::time::Instant::now()),
                super::ChunkPagerAction::Publish(_)
            ));
        }
        pager.mark_published();
        assert_eq!(
            pager.feed_input(b"q", std::time::Instant::now()),
            super::ChunkPagerAction::Completed
        );
    }

    #[test]
    fn async_pager_times_out_incomplete_escape_sequences_without_blocking() {
        let (mut pager, _terminal) = async_pager();
        pager.mark_published();
        let now = std::time::Instant::now();
        assert_eq!(
            pager.feed_input(b"\x1b[", now),
            super::ChunkPagerAction::None
        );
        assert!(pager.poll_timeout_ms(now).is_some());

        assert_eq!(
            pager.expire_input(now + std::time::Duration::from_millis(60)),
            super::ChunkPagerAction::None
        );
        assert!(pager.poll_timeout_ms(now).is_none());
        assert!(matches!(
            pager.feed_input(b" ", now + std::time::Duration::from_millis(61)),
            super::ChunkPagerAction::Publish(_)
        ));
    }

    #[test]
    fn async_pager_retains_original_capture_for_a_failed_publication() {
        let (mut pager, _terminal) = async_pager();
        let original = pager.take_original().unwrap();
        assert_eq!(original.as_bytes(), "capture ".repeat(2_000).as_bytes());
        assert!(!pager.is_publishing());
    }

}
