use std::ffi::CString;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nix::ioctl_read_bad;
use nix::ioctl_write_ptr_bad;
use nix::pty::{ForkptyResult, Winsize, forkpty};
use nix::sys::signal::{self, SigHandler, Signal};
use nix::sys::termios::{self, SetArg, Termios};
use nix::sys::wait::{WaitStatus, waitpid};
use nix::unistd::{Pid, pipe, read, write};

use crate::client::ipc::{ClipboardResult, ConnectionState, ReconnectBackoff, SessionClient};
use crate::clipboard_dispatch::ClipboardDispatch;
use crate::control::{ControlChannel, ControlMessage};
use crate::keybind::{self, KeybindWatcher};
use crate::keyboard::HotkeyMonitor;
use crate::sound::SoundPlayer;

ioctl_read_bad!(tiocgwinsz, libc::TIOCGWINSZ, Winsize);
ioctl_write_ptr_bad!(tiocswinsz, libc::TIOCSWINSZ, Winsize);

const CONTROL_FD: i32 = 3;
const COMMAND_BLOCK_NOTIFICATION_THRESHOLD: Duration = Duration::from_secs(30);

const DEFAULT_SKIP_LIST: &str = "\
# Commands listed here (one name per line) do not replace the clipboard when
# they produce no visible output. Output, including errors, is still captured.
# Blank lines and lines starting with # are ignored.
cd
";

static DEBUG_LOG_SEQUENCE: AtomicU64 = AtomicU64::new(1);
static DEBUG_LOG_START: OnceLock<Instant> = OnceLock::new();

fn debug_log(event: &str, details: &str) {
    let Some(path) = std::env::var_os("CVB_DEBUG_LOG") else {
        return;
    };

    let sequence = DEBUG_LOG_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mono_ns = DEBUG_LOG_START
        .get_or_init(Instant::now)
        .elapsed()
        .as_nanos();

    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };

    let _ = writeln!(
        file,
        "seq={sequence} mono_ns={mono_ns} event={event} {details}"
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MarkerEvent {
    Data(Vec<u8>),
    Start,
    Pathop,
    Skip,
    /// The shell read a line and needs more input to finish the command.
    Continue,
    Command(String),
    End(i32),
    /// The prompt hooks have run and the shell is about to read input.
    Ready,
    /// Readline's answer to the Ctrl+C probe: whether the edit line is empty.
    CtrlC {
        empty: bool,
    },
}

struct MarkerScanner {
    start: Vec<u8>,
    end_prefix: Vec<u8>,
    pathop: Vec<u8>,
    skip: Vec<u8>,
    cont: Vec<u8>,
    ready: Vec<u8>,
    ctrl_c_empty: Vec<u8>,
    ctrl_c_line: Vec<u8>,
    command_prefix: Vec<u8>,
    pending: Vec<u8>,
}

#[derive(Default)]
struct CaptureState {
    capturing: bool,
    captured: Vec<u8>,
}

/// One command of a pasted block as the shell grouped it: the source lines the
/// shell read for it, and how it ended.
struct BlockResult {
    source: Vec<String>,
    status: i32,
    rendered: Vec<u8>,
}

/// A pasted block of commands. CVB does not parse the text, and it does not
/// hand the whole paste to the terminal at once: a running program (sudo is
/// the known case) may read or discard pending terminal input, which would
/// swallow the commands after it. CVB keeps the lines and writes one at a
/// time, only when the shell is reading input again: after the continuation
/// prompt (CONT marker) or after the prompt hooks have run (READY marker).
///
/// The shell still says where each command ends: every line it reads ends in
/// either a continuation prompt (CONT) or a completed prompt (END), so counting
/// those markers accounts for every line, whatever it holds (a compound
/// command, a heredoc, an open quote, a trailing backslash, a blank line, a
/// comment). A marker with no line in flight (Ctrl+C at the prompt, a prompt
/// redraw) never consumes a line that was not sent.
struct CommandBlockCapture {
    /// Every line of the paste, blank ones included.
    lines: Vec<String>,
    /// Lines written to the shell; at most one ahead of `consumed`.
    dispatched: usize,
    /// Lines the shell has finished reading.
    consumed: usize,
    /// Ctrl+C: no further line is sent. The line in flight stays the shell's.
    cancelled: bool,
    /// Lines of the command the shell is still reading.
    open: Vec<String>,
    results: Vec<BlockResult>,
    /// When the first command in the pasted block actually started.
    started_at: Option<Instant>,
    /// At least one command in this block was actually executed.
    executed_any: bool,
}

fn is_command_line(line: &str) -> bool {
    let line = line.trim();
    !line.is_empty() && !line.starts_with('#')
}

/// Splits pasted text the way the shell reads it: `\n`, `\r\n` and a lone `\r`
/// each end a line.
fn split_pasted_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\n' => lines.push(std::mem::take(&mut line)),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(std::mem::take(&mut line));
            }
            _ => line.push(ch),
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

impl CommandBlockCapture {
    fn new(bytes: &[u8]) -> Self {
        Self {
            lines: split_pasted_lines(&String::from_utf8_lossy(bytes)),
            dispatched: 0,
            consumed: 0,
            cancelled: false,
            open: Vec::new(),
            results: Vec::new(),
            started_at: None,
            executed_any: false,
        }
    }

    /// Start timing once, when the shell begins executing this pasted block.
    fn command_started(&mut self) {
        self.started_at.get_or_insert_with(Instant::now);
    }

    /// A line was written to the shell and has not been read to the end yet.
    fn in_flight(&self) -> bool {
        self.dispatched > self.consumed
    }

    /// The next line to write, if the previous one has been read and the
    /// block was not cancelled. The caller writes it only when the shell is
    /// reading input.
    fn next_line(&mut self) -> Option<Vec<u8>> {
        if self.cancelled || self.in_flight() {
            return None;
        }
        let mut bytes = self.lines.get(self.dispatched)?.as_bytes().to_vec();
        bytes.push(b'\n');
        self.dispatched += 1;
        Some(bytes)
    }

    /// Ctrl+C: send nothing more.
    fn cancel(&mut self) {
        self.cancelled = true;
    }

    /// Nothing more will happen: every line was read, or the block was
    /// cancelled and the shell has finished with the line it had.
    fn done(&self) -> bool {
        self.finished() || (self.cancelled && !self.in_flight())
    }

    /// The shell read the next line and wants more input for the command.
    fn line_continues(&mut self) {
        if !self.in_flight() {
            return;
        }
        if let Some(line) = self.lines.get(self.consumed) {
            self.open.push(line.clone());
            self.consumed += 1;
        }
    }

    /// The shell read the next line and finished with it. `executed` holds the
    /// exit status and output when a command ran; it is `None` for a blank
    /// line, a comment, or input the shell refused to run.
    fn line_completes(&mut self, executed: Option<(i32, Vec<u8>)>, status: i32) {
        if !self.in_flight() {
            return;
        }
        let mut source = std::mem::take(&mut self.open);
        if let Some(line) = self.lines.get(self.consumed) {
            source.push(line.clone());
            self.consumed += 1;
        }

        match executed {
            Some((status, rendered)) => {
                self.executed_any = true;
                self.results.push(BlockResult {
                    source,
                    status,
                    rendered,
                });
            }
            None if source.iter().any(|line| is_command_line(line)) => {
                // A syntax error, for example. Blank lines and comments leave
                // the status of the previous command, so only real input counts.
                self.results.push(BlockResult {
                    source,
                    status,
                    rendered: format!(
                        "The shell did not run this input (exit {status}); a syntax error is the usual cause.\n"
                    )
                    .into_bytes(),
                });
            }
            None => {}
        }
    }

    /// Consume an internal repaste command without recording its empty output.
    /// Repaste republishes the previous capture; its own command result must
    /// never replace that clipboard content.
    fn line_completes_ignored(&mut self) {
        if !self.in_flight() {
            return;
        }
        self.open.clear();
        if self.lines.get(self.consumed).is_some() {
            self.consumed += 1;
        }
    }

    /// Every line has been read. The last command may still be open when the
    /// paste ended inside a compound command.
    fn finished(&self) -> bool {
        self.consumed >= self.lines.len()
    }
}

fn should_notify_command_block_completion(elapsed: Duration, terminal_unfocused: bool) -> bool {
    terminal_unfocused && elapsed > COMMAND_BLOCK_NOTIFICATION_THRESHOLD
}

/// Notify once, when a pasted block containing executed commands is complete.
/// Unknown focus state is deliberately treated as focused: never make noise
/// unless CVB has positively observed that this terminal lost focus.
fn notify_command_block_completion(
    block: &CommandBlockCapture,
    terminal_unfocused: bool,
    sound: Option<&SoundPlayer>,
) {
    if !block.executed_any {
        return;
    }

    let Some(started_at) = block.started_at else {
        return;
    };
    let elapsed = started_at.elapsed();
    if !should_notify_command_block_completion(elapsed, terminal_unfocused) {
        return;
    }

    debug_log(
        "command_block_completion_notification",
        &format!(
            "elapsed_ms={} terminal_unfocused=true sound_available={}",
            elapsed.as_millis(),
            sound.is_some()
        ),
    );

    if let Some(sound) = sound {
        sound.play("complete");
    }
}

#[cfg(test)]
mod command_block_notification_tests {
    use super::{
        COMMAND_BLOCK_NOTIFICATION_THRESHOLD, CommandBlockCapture,
        should_notify_command_block_completion,
    };
    use std::time::Duration;

    #[test]
    fn completion_at_thirty_seconds_does_not_notify() {
        assert!(!should_notify_command_block_completion(
            COMMAND_BLOCK_NOTIFICATION_THRESHOLD,
            true
        ));
    }

    #[test]
    fn completion_after_thirty_seconds_notifies_only_when_unfocused() {
        let elapsed = COMMAND_BLOCK_NOTIFICATION_THRESHOLD + Duration::from_millis(1);
        assert!(should_notify_command_block_completion(elapsed, true));
        assert!(!should_notify_command_block_completion(elapsed, false));
    }

    #[test]
    fn only_blocks_that_executed_a_command_are_notification_candidates() {
        let mut block = CommandBlockCapture::new(b"true\n");
        assert!(!block.executed_any);
        assert!(block.started_at.is_none());

        block.command_started();
        let first_start = block.started_at;
        block.command_started();
        assert_eq!(block.started_at, first_start);

        assert!(block.next_line().is_some());
        block.line_completes(Some((0, Vec::new())), 0);
        assert!(block.executed_any);
    }

    #[test]
    fn command_block_sends_one_line_per_shell_acknowledgement() {
        let mut block = CommandBlockCapture::new(b"first\n\nlast\n");

        assert_eq!(block.next_line().unwrap(), b"first\n");
        // Nothing more until the shell has read the first line.
        assert!(block.next_line().is_none());

        block.line_completes(Some((0, Vec::new())), 0);
        assert_eq!(block.next_line().unwrap(), b"\n");
        assert!(block.next_line().is_none());

        block.line_completes(None, 0);
        assert_eq!(block.next_line().unwrap(), b"last\n");
        block.line_completes(Some((0, Vec::new())), 0);

        assert!(block.done());
        assert!(block.next_line().is_none());
        assert_eq!(block.results.len(), 2);
    }

    #[test]
    fn marker_without_a_line_in_flight_consumes_nothing() {
        // Ctrl+C at an empty prompt or a prompt redraw produces markers while
        // CVB has not sent the line yet.
        let mut block = CommandBlockCapture::new(b"first\nsecond\n");

        block.line_completes(None, 130);
        block.line_continues();
        block.line_completes_ignored();

        assert_eq!(block.consumed, 0);
        assert!(block.results.is_empty());
        assert_eq!(block.next_line().unwrap(), b"first\n");
    }

    #[test]
    fn cancelled_block_sends_nothing_more_and_reports_unsent_lines() {
        let mut block = CommandBlockCapture::new(b"sleep 30\necho AFTER\ntrue\n");
        assert_eq!(block.next_line().unwrap(), b"sleep 30\n");

        block.cancel();
        // The interrupted command still belongs to the shell.
        assert!(!block.done());
        block.line_completes(Some((130, b"^C\n".to_vec())), 130);

        assert!(block.done());
        assert!(block.next_line().is_none());
        let report = String::from_utf8(super::render_command_block_report(&block)).unwrap();
        assert!(report.contains("Command 1/1: sleep 30"), "{report}");
        assert!(report.contains("Exit status: 130 (FAIL)"), "{report}");
        assert!(
            report.contains(
                "Not started, cancelled with Ctrl+C (2 lines):\n    echo AFTER\n    true\n"
            ),
            "{report}"
        );
        assert!(!report.contains("echo AFTER\nExit status"), "{report}");
    }

    #[test]
    fn cancel_during_a_continuation_reports_the_open_command_incomplete() {
        let mut block = CommandBlockCapture::new(b"for i in 1 2; do\n  echo $i\ndone\ntrue\n");
        assert!(block.next_line().is_some());
        block.line_continues();

        // Ctrl+C at the continuation prompt: nothing is in flight.
        block.cancel();

        assert!(block.done());
        assert!(block.next_line().is_none());
        let report = String::from_utf8(super::render_command_block_report(&block)).unwrap();
        assert!(report.contains("Command 1/1: for i in 1 2; do"), "{report}");
        assert!(
            report.contains("INCOMPLETE (cancelled with Ctrl+C)"),
            "{report}"
        );
        assert!(
            report.contains("cancelled with Ctrl+C (3 lines)"),
            "{report}"
        );
    }

    #[test]
    fn crlf_and_unicode_lines_are_sent_with_a_plain_newline() {
        let mut block = CommandBlockCapture::new("echo ä\r\necho ✓\r\n".as_bytes());

        assert_eq!(block.next_line().unwrap(), "echo ä\n".as_bytes());
        block.line_completes(Some((0, Vec::new())), 0);
        assert_eq!(block.next_line().unwrap(), "echo ✓\n".as_bytes());
    }

    #[test]
    fn short_command_blocks_never_notify() {
        assert!(!should_notify_command_block_completion(
            Duration::from_secs(2),
            true
        ));
    }
}

fn push_source(report: &mut String, index: usize, total: usize, source: &[String]) {
    if source.len() == 1 {
        report.push_str(&format!("Command {index}/{total}: {}\n", source[0].trim()));
    } else {
        report.push_str(&format!("Command {index}/{total}:\n"));
        for line in source {
            report.push_str(&format!("    {line}\n"));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CommandBlockSummary {
    passed: usize,
    failed: usize,
    incomplete: usize,
    not_started: usize,
}

impl CommandBlockSummary {
    fn colored(self) -> String {
        fn count(n: usize, label: &str, color: u8) -> String {
            if n == 0 {
                format!("{n} {label}")
            } else {
                format!("\x1b[{color}m{n} {label}\x1b[0m")
            }
        }
        let mut text = format!("{}, {}, {}",
            count(self.passed, "passed", 32),
            count(self.failed, "failed", 31),
            count(self.incomplete, "incomplete", 33));
        if self.not_started != 0 {
            text.push_str(", ");
            text.push_str(&count(self.not_started, "not started", 33));
        }
        text
    }

    fn plain(self) -> String {
        let mut text = format!("{} passed, {} failed, {} incomplete", self.passed, self.failed, self.incomplete);
        if self.not_started != 0 {
            text.push_str(&format!(", {} not started", self.not_started));
        }
        text
    }
}

fn command_block_report_parts(block: &CommandBlockCapture) -> (CommandBlockSummary, Vec<String>, Vec<&String>) {
    // Whatever the shell had not finished when the report was made: the
    // command it was reading or running, then lines it never reached.
    let mut running = block.open.clone();
    let mut not_started_from = block.consumed;
    if block.in_flight()
        && let Some(line) = block.lines.get(block.consumed)
    {
        running.push(line.clone());
        not_started_from = block.consumed + 1;
    }
    if !running.iter().any(|line| is_command_line(line)) {
        running.clear();
    }
    let not_started: Vec<&String> = block
        .lines
        .iter()
        .skip(not_started_from)
        .filter(|line| is_command_line(line))
        .collect();

    let passed = block.results.iter().filter(|result| result.status == 0).count();
    let summary = CommandBlockSummary {
        passed,
        failed: block.results.len() - passed,
        incomplete: usize::from(!running.is_empty()),
        not_started: not_started.len(),
    };
    (summary, running, not_started)
}

fn render_command_block_report(block: &CommandBlockCapture) -> Vec<u8> {
    let (summary, running, not_started) = command_block_report_parts(block);
    let total = block.results.len() + usize::from(!running.is_empty());
    let mut report = String::from("Command block results:\n\n");

    for (index, result) in block.results.iter().enumerate() {
        push_source(&mut report, index + 1, total, &result.source);
        report.push_str(&String::from_utf8_lossy(&result.rendered));
        if !result.rendered.ends_with(b"\n") {
            report.push('\n');
        }

        if result.status == 0 {
            report.push_str("Exit status: 0 (PASS)\n\n");
        } else {
            report.push_str(&format!("Exit status: {} (FAIL)\n\n", result.status));
        }
    }

    if summary.incomplete == 1 {
        push_source(&mut report, total, total, &running);
        if block.cancelled {
            report.push_str("Exit status: INCOMPLETE (cancelled with Ctrl+C)\n\n");
        } else {
            report.push_str("Exit status: INCOMPLETE (no completion marker received)\n\n");
        }
    }

    if !not_started.is_empty() {
        if block.cancelled {
            report.push_str(&format!(
                "Not started, cancelled with Ctrl+C ({} lines):\n",
                not_started.len()
            ));
        } else {
            report.push_str(&format!("Not started ({} lines):\n", not_started.len()));
        }
        for line in &not_started {
            report.push_str(&format!("    {}\n", line.trim()));
        }
        report.push('\n');
    }

    report.push_str("Command block: ");
    report.push_str(&summary.plain());
    report.push_str(".\n");

    report.into_bytes()
}

impl CaptureState {
    fn start(&mut self) {
        if !self.capturing {
            self.capturing = true;
            self.captured.clear();
        }
    }

    fn push(&mut self, data: &[u8]) {
        if self.capturing {
            self.captured.extend_from_slice(data);
        }
    }

    fn end(&mut self) -> Vec<u8> {
        self.capturing = false;
        std::mem::take(&mut self.captured)
    }
}

#[cfg(test)]
mod capture_state_tests {
    use super::CaptureState;

    #[test]
    fn captures_data_between_start_and_end() {
        let mut capture = CaptureState::default();

        capture.start();
        capture.push(b"ONE\n");
        capture.push(b"TWO\n");

        assert_eq!(capture.end(), b"ONE\nTWO\n");
    }

    #[test]
    fn repeated_start_keeps_existing_capture() {
        let mut capture = CaptureState::default();

        capture.start();
        capture.push(b"ONE\n");
        capture.start();
        capture.push(b"TWO\n");

        assert_eq!(capture.end(), b"ONE\nTWO\n");
    }

    #[test]
    fn ignores_data_before_start() {
        let mut capture = CaptureState::default();

        capture.push(b"IGNORED\n");

        assert_eq!(capture.end(), b"");
    }

    #[test]
    fn end_returns_capture_and_resets_state() {
        let mut capture = CaptureState::default();

        capture.start();
        capture.push(b"ONE\n");

        assert_eq!(capture.end(), b"ONE\n");
        assert_eq!(capture.end(), b"");
    }

    #[test]
    fn new_capture_starts_clean_after_end() {
        let mut capture = CaptureState::default();

        capture.start();
        capture.push(b"ONE\n");
        assert_eq!(capture.end(), b"ONE\n");

        capture.start();
        capture.push(b"TWO\n");

        assert_eq!(capture.end(), b"TWO\n");
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
enum TranscriptSegment {
    Terminal(Vec<u8>),
    Literal(Vec<u8>),
}

#[allow(dead_code)]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Transcript {
    segments: Vec<TranscriptSegment>,
}

#[allow(dead_code)]
impl Transcript {
    fn push_terminal(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }

        if let Some(TranscriptSegment::Terminal(previous)) = self.segments.last_mut() {
            previous.extend_from_slice(data);
        } else {
            self.segments
                .push(TranscriptSegment::Terminal(data.to_vec()));
        }
    }

    fn push_literal(&mut self, data: &[u8]) {
        if !data.is_empty() {
            self.segments
                .push(TranscriptSegment::Literal(data.to_vec()));
        }
    }
}

fn render_terminal_segment(bytes: &[u8], rows: u16, cols: u16) -> String {
    let mut renderer = vt100::Parser::new(rows, cols, bytes.len());
    renderer.process(bytes);

    screen_to_text(&mut renderer)
}

/// True when there is no literal content and no terminal segment with visible text.
fn transcript_is_visibly_empty(transcript: &Transcript, rows: u16, cols: u16) -> bool {
    transcript.segments.iter().all(|segment| match segment {
        TranscriptSegment::Terminal(bytes) => render_terminal_segment(bytes, rows, cols).is_empty(),
        TranscriptSegment::Literal(_) => false,
    })
}

fn render_transcript(
    transcript: &Transcript,
    rows: u16,
    cols: u16,
    status: i32,
    commands: &[String],
) -> Vec<u8> {
    let mut output = Vec::new();

    for segment in &transcript.segments {
        match segment {
            TranscriptSegment::Terminal(bytes) => {
                let text = render_terminal_segment(bytes, rows, cols);
                if !text.is_empty() {
                    output.extend_from_slice(b"Terminal output:\n");
                    output.extend_from_slice(text.as_bytes());

                    if !text.ends_with('\n') {
                        output.push(b'\n');
                    }
                }
            }
            TranscriptSegment::Literal(bytes) => {
                output.extend_from_slice(bytes);
            }
        }
    }

    if output.is_empty() {
        let message = if commands.len() == 1 {
            let command = &commands[0];
            if status == 0 {
                format!(
                    "The command `{command}` completed successfully (exit 0) and produced no visible output."
                )
            } else {
                format!(
                    "The command `{command}` failed (exit {status}) and produced no visible output."
                )
            }
        } else if commands.len() > 1 {
            let mut message = format!(
                "The command block finished with exit {status} and produced no visible output.\nCommands observed:\n"
            );
            for command in commands {
                message.push_str("- ");
                message.push_str(command);
                message.push('\n');
            }
            message.trim_end().to_string()
        } else if status == 0 {
            "The command completed successfully (exit 0) and produced no visible output."
                .to_string()
        } else {
            format!("The command failed (exit {status}) and produced no visible output.")
        };
        output.extend_from_slice(message.as_bytes());
    }

    output
}

#[cfg(test)]
mod transcript_tests {
    use super::{
        CommandBlockCapture, Transcript, TranscriptSegment, render_command_block_report,
        render_transcript, split_pasted_lines, transcript_is_visibly_empty,
    };

    #[test]
    fn command_block_report_marks_the_unfinished_command_and_lists_unstarted_lines() {
        let mut block =
            CommandBlockCapture::new(b"printf one\nexec sleep 30\n# note\ntrue\nfalse\n");
        assert!(block.next_line().is_some());
        block.line_completes(Some((0, b"one\n".to_vec())), 0);
        // `exec sleep 30` is sent; the shell never reports back.
        assert!(block.next_line().is_some());

        let report = String::from_utf8(render_command_block_report(&block)).unwrap();

        assert!(report.contains("Command 1/2: printf one"));
        assert!(report.contains("Exit status: 0 (PASS)"));
        assert!(report.contains("Command 2/2: exec sleep 30"));
        assert!(report.contains("Exit status: INCOMPLETE"));
        assert!(report.contains("Not started (2 lines):\n    true\n    false\n"));
        assert!(report.contains("Command block: 1 passed, 0 failed, 1 incomplete, 2 not started."));
    }

    #[test]
    fn command_block_groups_lines_by_the_shells_prompts() {
        let mut block = CommandBlockCapture::new(
            b"if true; then\n  echo yes\nfi\n\n# note\ncat <<EOF\n\nbody\nEOF\ntrue\n",
        );
        // if / echo continue, fi completes the command.
        assert!(block.next_line().is_some());
        block.line_continues();
        assert!(block.next_line().is_some());
        block.line_continues();
        assert!(block.next_line().is_some());
        block.line_completes(Some((0, b"yes\n".to_vec())), 0);
        // blank line and comment: the shell ran nothing.
        assert!(block.next_line().is_some());
        block.line_completes(None, 0);
        assert!(block.next_line().is_some());
        block.line_completes(None, 0);
        // heredoc: the command line, a blank line and the body continue.
        assert!(block.next_line().is_some());
        block.line_continues();
        assert!(block.next_line().is_some());
        block.line_continues();
        assert!(block.next_line().is_some());
        block.line_continues();
        assert!(!block.finished());
        assert!(block.next_line().is_some());
        block.line_completes(Some((0, b"\nbody\n".to_vec())), 0);
        assert!(block.next_line().is_some());
        block.line_completes(Some((0, Vec::new())), 0);

        assert!(block.finished());
        assert_eq!(block.results.len(), 3);
        assert_eq!(
            block.results[0].source,
            vec!["if true; then", "  echo yes", "fi"]
        );
        assert_eq!(block.results[1].source.len(), 4);

        let report = String::from_utf8(render_command_block_report(&block)).unwrap();
        assert!(report.contains("Command 1/3:\n    if true; then\n      echo yes\n    fi\n"));
        assert!(report.contains("Command block: 3 passed, 0 failed, 0 incomplete."));
    }

    #[test]
    fn command_block_reports_input_the_shell_refused_to_run() {
        let mut block = CommandBlockCapture::new(b"fi\n");
        assert!(block.next_line().is_some());
        block.line_completes(None, 2);

        let report = String::from_utf8(render_command_block_report(&block)).unwrap();
        assert!(report.contains("Command 1/1: fi"));
        assert!(report.contains("The shell did not run this input (exit 2)"));
        assert!(report.contains("Exit status: 2 (FAIL)"));
        assert!(report.contains("Command block: 0 passed, 1 failed, 0 incomplete."));
    }

    #[test]
    fn ignored_internal_command_is_consumed_without_a_result() {
        let mut block = CommandBlockCapture::new(b"cvb repaste\n");

        assert!(block.next_line().is_some());
        block.line_completes_ignored();

        assert!(block.finished());
        assert!(block.results.is_empty());
    }

    #[test]
    fn ignored_internal_command_preserves_other_command_results() {
        let mut block = CommandBlockCapture::new(b"printf before\ncvb repaste\n");
        assert!(block.next_line().is_some());
        block.line_completes(Some((0, b"before\n".to_vec())), 0);

        assert!(block.next_line().is_some());
        block.line_completes_ignored();

        assert!(block.finished());
        assert_eq!(block.results.len(), 1);
        assert_eq!(block.results[0].source, vec!["printf before"]);
    }

    #[test]
    fn command_block_that_ends_inside_a_compound_command_is_reported_incomplete() {
        let mut block = CommandBlockCapture::new(b"true\nif true; then\n");
        assert!(block.next_line().is_some());
        block.line_completes(Some((0, Vec::new())), 0);
        assert!(block.next_line().is_some());
        block.line_continues();

        assert!(block.finished());
        let report = String::from_utf8(render_command_block_report(&block)).unwrap();
        assert!(report.contains("Command 2/2: if true; then\n"));
        assert!(report.contains("Exit status: INCOMPLETE"));
        assert!(report.contains("Command block: 1 passed, 0 failed, 1 incomplete."));
    }

    #[test]
    fn pasted_text_is_split_into_lines_like_the_shell_reads_it() {
        assert_eq!(
            split_pasted_lines("a\nb\r\nc\rd\n\n"),
            vec!["a", "b", "c", "d", ""]
        );
        assert_eq!(split_pasted_lines("a\nb"), vec!["a", "b"]);
        assert!(split_pasted_lines("").is_empty());
    }

    #[test]
    fn renders_terminal_and_preserves_literal_bytes_in_order() {
        let mut transcript = Transcript::default();

        transcript.push_terminal(b"\x1b[31mRED\x1b[0m\r\n");
        transcript.push_literal(b"[file.txt]\n--------\n\x1b[31mRAW\x1b[0m\n");
        transcript.push_terminal(b"NEXT\r\n");

        let rendered = render_transcript(&transcript, 24, 80, 0, &[]);

        assert_eq!(
            rendered,
            b"Terminal output:\nRED\n[file.txt]\n--------\n\x1b[31mRAW\x1b[0m\nTerminal output:\nNEXT\n"
        );
    }

    #[test]
    fn empty_transcript_is_visibly_empty() {
        assert!(transcript_is_visibly_empty(&Transcript::default(), 24, 80));
    }

    #[test]
    fn terminal_segment_without_text_is_visibly_empty() {
        let mut transcript = Transcript::default();

        transcript.push_terminal(b"\x1b[0m\r\n\r\n");

        assert!(transcript_is_visibly_empty(&transcript, 24, 80));
    }

    #[test]
    fn terminal_text_is_not_visibly_empty() {
        let mut transcript = Transcript::default();

        transcript.push_terminal(b"bash: cd: /nope: No such file or directory\r\n");

        assert!(!transcript_is_visibly_empty(&transcript, 24, 80));
    }

    #[test]
    fn literal_segment_is_not_visibly_empty() {
        let mut transcript = Transcript::default();

        transcript.push_literal(b"[file.txt]\n--------\n");

        assert!(!transcript_is_visibly_empty(&transcript, 24, 80));
    }

    #[test]
    fn renders_empty_transcript_as_success_status() {
        let transcript = Transcript::default();

        assert_eq!(
            render_transcript(&transcript, 24, 80, 0, &[]),
            b"The command completed successfully (exit 0) and produced no visible output."
        );
    }

    #[test]
    fn renders_empty_transcript_with_single_command() {
        let transcript = Transcript::default();
        let commands = vec!["git diff --check".to_string()];

        assert_eq!(
            render_transcript(&transcript, 24, 80, 0, &commands),
            b"The command `git diff --check` completed successfully (exit 0) and produced no visible output."
        );
    }

    #[test]
    fn renders_empty_transcript_with_multiple_commands_and_final_status() {
        let transcript = Transcript::default();
        let commands = vec![
            "zig build test".to_string(),
            "zig build".to_string(),
            "git diff --check".to_string(),
        ];

        assert_eq!(
            render_transcript(&transcript, 24, 80, 0, &commands),
            b"The command block finished with exit 0 and produced no visible output.\nCommands observed:\n- zig build test\n- zig build\n- git diff --check"
        );
    }

    #[test]
    fn renders_empty_transcript_as_failure_status() {
        let transcript = Transcript::default();

        assert_eq!(
            render_transcript(&transcript, 24, 80, 7, &[]),
            b"The command failed (exit 7) and produced no visible output."
        );
    }

    #[test]
    fn preserves_terminal_and_literal_segments_in_order() {
        let mut transcript = Transcript::default();

        transcript.push_terminal(b"command output\n");
        transcript.push_literal(b"\x1b[31mfile contents\x1b[0m");
        transcript.push_terminal(b"next command output\n");

        assert_eq!(
            transcript.segments,
            vec![
                TranscriptSegment::Terminal(b"command output\n".to_vec()),
                TranscriptSegment::Literal(b"\x1b[31mfile contents\x1b[0m".to_vec()),
                TranscriptSegment::Terminal(b"next command output\n".to_vec()),
            ]
        );
    }

    #[test]
    fn combines_adjacent_terminal_chunks() {
        let mut transcript = Transcript::default();

        transcript.push_terminal(b"\x1b[");
        transcript.push_terminal(b"31mred\x1b[0m");

        assert_eq!(
            transcript.segments,
            vec![TranscriptSegment::Terminal(b"\x1b[31mred\x1b[0m".to_vec())]
        );
    }

    #[test]
    fn ignores_empty_segments() {
        let mut transcript = Transcript::default();

        transcript.push_terminal(b"");
        transcript.push_literal(b"");

        assert!(transcript.segments.is_empty());
    }
}

impl MarkerScanner {
    fn new() -> Self {
        Self {
            start: b"\x1b]777;CVB;START\x07".to_vec(),
            end_prefix: b"\x1b]777;CVB;END;".to_vec(),
            pathop: b"\x1b]777;CVB;PATHOP\x07".to_vec(),
            skip: b"\x1b]777;CVB;SKIP\x07".to_vec(),
            cont: b"\x1b]777;CVB;CONT\x07".to_vec(),
            ready: b"\x1b]777;CVB;READY\x07".to_vec(),
            ctrl_c_empty: b"\x1b]777;CVB;CTRLC;EMPTY\x07".to_vec(),
            ctrl_c_line: b"\x1b]777;CVB;CTRLC;LINE\x07".to_vec(),
            command_prefix: b"\x1b]777;CVB;COMMAND;".to_vec(),
            pending: Vec::new(),
        }
    }

    fn process(&mut self, data: &[u8]) -> Vec<MarkerEvent> {
        self.pending.extend_from_slice(data);

        let mut events = Vec::new();

        loop {
            let command_position = find_subslice(&self.pending, &self.command_prefix);
            let marker = [
                (
                    find_subslice(&self.pending, &self.start),
                    self.start.len(),
                    MarkerEvent::Start,
                ),
                (
                    find_subslice(&self.pending, &self.pathop),
                    self.pathop.len(),
                    MarkerEvent::Pathop,
                ),
                (
                    find_subslice(&self.pending, &self.skip),
                    self.skip.len(),
                    MarkerEvent::Skip,
                ),
                (
                    find_subslice(&self.pending, &self.cont),
                    self.cont.len(),
                    MarkerEvent::Continue,
                ),
                (
                    find_subslice(&self.pending, &self.ready),
                    self.ready.len(),
                    MarkerEvent::Ready,
                ),
                (
                    find_subslice(&self.pending, &self.ctrl_c_empty),
                    self.ctrl_c_empty.len(),
                    MarkerEvent::CtrlC { empty: true },
                ),
                (
                    find_subslice(&self.pending, &self.ctrl_c_line),
                    self.ctrl_c_line.len(),
                    MarkerEvent::CtrlC { empty: false },
                ),
            ]
            .into_iter()
            .filter_map(|(position, length, event)| {
                position.map(|position| (position, length, event))
            })
            .min_by_key(|(position, _, _)| *position);

            let end_position = find_subslice(&self.pending, &self.end_prefix);

            if let Some(command_position) = command_position
                && marker
                    .as_ref()
                    .is_none_or(|(position, _, _)| command_position <= *position)
                && end_position.is_none_or(|position| command_position <= position)
            {
                if command_position > 0 {
                    events.push(MarkerEvent::Data(
                        self.pending.drain(..command_position).collect(),
                    ));
                    continue;
                }

                let payload_start = self.command_prefix.len();
                let Some(payload_end) = self.pending[payload_start..]
                    .iter()
                    .position(|byte| *byte == b'\x07')
                    .map(|position| payload_start + position)
                else {
                    break;
                };

                let decoded = decode_hex(&self.pending[payload_start..payload_end]);
                self.pending.drain(..=payload_end);

                if let Some(command) = decoded {
                    events.push(MarkerEvent::Command(
                        String::from_utf8_lossy(&command).into_owned(),
                    ));
                }
                continue;
            }

            if let Some(end_position) = end_position
                && marker
                    .as_ref()
                    .is_none_or(|(position, _, _)| end_position <= *position)
            {
                if end_position > 0 {
                    events.push(MarkerEvent::Data(
                        self.pending.drain(..end_position).collect(),
                    ));
                    continue;
                }

                let marker_length = self.end_prefix.len() + 4;
                if self.pending.len() < marker_length {
                    break;
                }

                let status_bytes = &self.pending[self.end_prefix.len()..self.end_prefix.len() + 3];
                let terminator = self.pending[self.end_prefix.len() + 3];

                if status_bytes.iter().all(u8::is_ascii_digit) && terminator == b'\x07' {
                    let status = status_bytes
                        .iter()
                        .fold(0, |value, digit| value * 10 + i32::from(digit - b'0'));
                    self.pending.drain(..marker_length);
                    events.push(MarkerEvent::End(status));
                } else {
                    events.push(MarkerEvent::Data(self.pending.drain(..1).collect()));
                }
                continue;
            }

            let Some((position, length, event)) = marker else {
                break;
            };

            if position > 0 {
                events.push(MarkerEvent::Data(self.pending.drain(..position).collect()));
            }

            self.pending.drain(..length);
            events.push(event);
        }

        if !self.pending.is_empty() {
            // An unfinished command or end marker is held back whole.
            let command_unfinished = self.pending.starts_with(&self.command_prefix)
                && !self.pending[self.command_prefix.len()..].contains(&b'\x07');
            let end_unfinished = self.pending.starts_with(&self.end_prefix)
                && self.pending.len() < self.end_prefix.len() + 4;
            let keep = if command_unfinished || end_unfinished {
                self.pending.len()
            } else {
                [
                    self.start.as_slice(),
                    self.end_prefix.as_slice(),
                    self.pathop.as_slice(),
                    self.skip.as_slice(),
                    self.cont.as_slice(),
                    self.ready.as_slice(),
                    self.ctrl_c_empty.as_slice(),
                    self.ctrl_c_line.as_slice(),
                    self.command_prefix.as_slice(),
                ]
                .iter()
                .map(|marker| {
                    (1..=self.pending.len().min(marker.len()))
                        .rev()
                        .find(|length| self.pending.ends_with(&marker[..*length]))
                        .unwrap_or(0)
                })
                .max()
                .unwrap_or(0)
            };

            if self.pending.len() > keep {
                let split_at = self.pending.len() - keep;
                events.push(MarkerEvent::Data(self.pending.drain(..split_at).collect()));
            }
        }

        events
    }
}

fn decode_hex(bytes: &[u8]) -> Option<Vec<u8>> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }

    let mut decoded = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        decoded.push(((high << 4) | low) as u8);
    }
    Some(decoded)
}

#[cfg(test)]
mod marker_scanner_tests {
    use super::{MarkerEvent, MarkerScanner};

    #[test]
    fn osc133_shell_integration_passes_through_without_becoming_cvb_events() {
        let mut scanner = MarkerScanner::new();
        let markers = b"\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07\x1b]133;D;0\x07";

        let mut events = scanner.process(markers);
        events.extend(scanner.process(b"012345678901234567890123456789"));

        let forwarded: Vec<u8> = events
            .into_iter()
            .flat_map(|event| match event {
                MarkerEvent::Data(data) => data,
                other => panic!("OSC 133 must not become a CVB event: {other:?}"),
            })
            .collect();

        assert!(forwarded.starts_with(markers));
    }

    #[test]
    fn ctrl_c_probe_answers_are_recognized() {
        let mut scanner = MarkerScanner::new();
        assert_eq!(
            scanner.process(b"\x1b]777;CVB;CTRLC;EMPTY\x07P> "),
            vec![
                MarkerEvent::CtrlC { empty: true },
                MarkerEvent::Data(b"P> ".to_vec())
            ]
        );
        let line = b"\x1b]777;CVB;CTRLC;LINE\x07";
        assert_eq!(scanner.process(&line[..12]), vec![]);
        assert_eq!(
            scanner.process(&line[12..]),
            vec![MarkerEvent::CtrlC { empty: false }]
        );
    }

    #[test]
    fn ready_marker_is_recognized_whole_and_split_across_reads() {
        let mut scanner = MarkerScanner::new();
        let marker = b"\x1b]777;CVB;READY\x07";

        assert_eq!(
            scanner.process(b"\x1b]777;CVB;END;000\x07prompt\x1b]777;CVB;READY\x07"),
            vec![
                MarkerEvent::End(0),
                MarkerEvent::Data(b"prompt".to_vec()),
                MarkerEvent::Ready
            ]
        );
        assert_eq!(scanner.process(&marker[..9]), vec![]);
        assert_eq!(scanner.process(&marker[9..]), vec![MarkerEvent::Ready]);
    }

    #[test]
    fn recognizes_pathop_split_at_sixteenth_byte() {
        let marker = b"\x1b]777;CVB;PATHOP\x07";
        assert_eq!(marker.len(), 17);

        let mut scanner = MarkerScanner::new();

        assert_eq!(scanner.process(&marker[..16]), Vec::<MarkerEvent>::new());

        assert_eq!(scanner.process(&marker[16..]), vec![MarkerEvent::Pathop]);
    }

    #[test]
    fn recognizes_bracketed_paste_marker_sequence() {
        let mut scanner = MarkerScanner::new();

        let events = scanner.process(
            b"\x1b]777;CVB;START\x07\x1b]777;CVB;PATHOP\x07\x1b]777;CVB;START\x07\x1b]777;CVB;PATHOP\x07\x1b]777;CVB;START\x07\x1b]777;CVB;END;000\x07",
        );

        assert_eq!(
            events,
            vec![
                MarkerEvent::Start,
                MarkerEvent::Pathop,
                MarkerEvent::Start,
                MarkerEvent::Pathop,
                MarkerEvent::Start,
                MarkerEvent::End(0),
            ]
        );
    }

    #[test]
    fn recognizes_skip_marker_before_end() {
        let mut scanner = MarkerScanner::new();

        let events =
            scanner.process(b"\x1b]777;CVB;START\x07\x1b]777;CVB;SKIP\x07\x1b]777;CVB;END;000\x07");

        assert_eq!(
            events,
            vec![MarkerEvent::Start, MarkerEvent::Skip, MarkerEvent::End(0)]
        );
    }

    #[test]
    fn recognizes_skip_marker_split_across_reads() {
        let marker = b"\x1b]777;CVB;SKIP\x07";
        let mut scanner = MarkerScanner::new();

        assert_eq!(scanner.process(&marker[..10]), Vec::<MarkerEvent>::new());
        assert_eq!(scanner.process(&marker[10..]), vec![MarkerEvent::Skip]);
    }

    #[test]
    fn recognizes_command_metadata() {
        let mut scanner = MarkerScanner::new();

        assert_eq!(
            scanner.process(b"\x1b]777;CVB;COMMAND;6769742064696666202d2d636865636b\x07"),
            vec![MarkerEvent::Command("git diff --check".to_string())]
        );
    }

    #[test]
    fn repaste_command_metadata_precedes_its_end_marker() {
        let mut scanner = MarkerScanner::new();

        assert_eq!(
            scanner.process(
                b"\x1b]777;CVB;COMMAND;6376622072657061737465\x07\x1b]777;CVB;END;000\x07"
            ),
            vec![
                MarkerEvent::Command("cvb repaste".to_string()),
                MarkerEvent::End(0),
            ]
        );
    }

    #[test]
    fn recognizes_command_metadata_split_across_reads() {
        let marker = b"\x1b]777;CVB;COMMAND;7072696e7466202768656c6c6f2727\x07";
        let mut scanner = MarkerScanner::new();

        assert!(scanner.process(&marker[..23]).is_empty());
        assert_eq!(
            scanner.process(&marker[23..]),
            vec![MarkerEvent::Command("printf 'hello''".to_string())]
        );
    }

    #[test]
    fn ignores_malformed_command_metadata() {
        let mut scanner = MarkerScanner::new();

        assert!(scanner.process(b"\x1b]777;CVB;COMMAND;xyz\x07").is_empty());
    }

    #[test]
    fn recognizes_start_and_end_markers() {
        let mut scanner = MarkerScanner::new();

        let mut events =
            scanner.process(b"before\x1b]777;CVB;START\x07ONE\x1b]777;CVB;END;000\x07after");

        events.extend(scanner.process(b"0123456789012345"));

        assert_eq!(
            events,
            vec![
                MarkerEvent::Data(b"before".to_vec()),
                MarkerEvent::Start,
                MarkerEvent::Data(b"ONE".to_vec()),
                MarkerEvent::End(0),
                MarkerEvent::Data(b"after".to_vec()),
                MarkerEvent::Data(b"0123456789012345".to_vec()),
            ]
        );
    }

    #[test]
    fn preserves_data_between_markers() {
        let mut scanner = MarkerScanner::new();

        let events = scanner.process(b"\x1b]777;CVB;START\x07ONE\nTWO\n\x1b]777;CVB;END;000\x07");

        assert_eq!(
            events,
            vec![
                MarkerEvent::Start,
                MarkerEvent::Data(b"ONE\nTWO\n".to_vec()),
                MarkerEvent::End(0),
            ]
        );
    }

    #[test]
    fn recognizes_marker_split_across_reads() {
        let mut scanner = MarkerScanner::new();

        assert_eq!(
            scanner.process(b"\x1b]777;CVB;ST"),
            Vec::<MarkerEvent>::new()
        );

        let events = scanner.process(b"ART\x07ONE\x1b]777;CVB;END;000\x07");

        assert_eq!(
            events,
            vec![
                MarkerEvent::Start,
                MarkerEvent::Data(b"ONE".to_vec()),
                MarkerEvent::End(0),
            ]
        );
    }

    #[test]
    fn recognizes_nonzero_exit_status() {
        let mut scanner = MarkerScanner::new();

        assert_eq!(
            scanner.process(b"\x1b]777;CVB;END;127\x07"),
            vec![MarkerEvent::End(127)]
        );
    }

    #[test]
    fn recognizes_exit_status_marker_split_across_reads() {
        let marker = b"\x1b]777;CVB;END;017\x07";
        let mut scanner = MarkerScanner::new();

        assert_eq!(scanner.process(&marker[..17]), Vec::<MarkerEvent>::new());
        assert_eq!(scanner.process(&marker[17..]), vec![MarkerEvent::End(17)]);
    }
}

#[cfg(test)]
mod skip_file_tests {
    use super::{DEFAULT_SKIP_LIST, ensure_skip_file, skip_file_path};
    use std::ffi::OsString;
    use std::path::PathBuf;

    #[test]
    fn prefers_xdg_config_home() {
        assert_eq!(
            skip_file_path(Some("/x/config".into()), Some("/home/u".into())),
            Some(PathBuf::from("/x/config/cvb/skip"))
        );
    }

    #[test]
    fn falls_back_to_home_dot_config() {
        assert_eq!(
            skip_file_path(None, Some("/home/u".into())),
            Some(PathBuf::from("/home/u/.config/cvb/skip"))
        );
    }

    #[test]
    fn empty_xdg_config_home_counts_as_unset() {
        assert_eq!(
            skip_file_path(Some(OsString::new()), Some("/home/u".into())),
            Some(PathBuf::from("/home/u/.config/cvb/skip"))
        );
    }

    #[test]
    fn no_location_without_xdg_or_home() {
        assert_eq!(skip_file_path(None, None), None);
    }

    #[test]
    fn creates_default_file_once_and_keeps_user_edits() {
        let dir = std::env::temp_dir().join(format!("cvb-skip-test-{}", std::process::id()));
        let path = dir.join("cvb").join("skip");
        let _ = std::fs::remove_dir_all(&dir);

        ensure_skip_file(&path);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DEFAULT_SKIP_LIST);

        std::fs::write(&path, "pushd\n").unwrap();
        ensure_skip_file(&path);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "pushd\n");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }

    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

static mut SIGWINCH_PIPE: Option<i32> = None;

extern "C" fn handle_sigwinch(_: libc::c_int) {
    unsafe {
        if let Some(fd) = SIGWINCH_PIPE {
            let _ = libc::write(fd, &[1u8] as *const u8 as *const libc::c_void, 1);
        }
    }
}

fn capture_terminal_output(capture: &mut CaptureState, transcript: &mut Transcript, output: &[u8]) {
    if capture.capturing {
        transcript.push_terminal(output);
        capture.push(output);
    }
}
pub(crate) fn run(rcfile: &Path, service_client: Option<SessionClient>) -> Result<i32, String> {
    let stdin = io::stdin();

    let original_termios = termios::tcgetattr(stdin.as_fd())
        .map_err(|error| format!("CVB: unable to read terminal settings: {error}"))?;

    let raw_termios = make_raw(&original_termios);

    termios::tcsetattr(stdin.as_fd(), SetArg::TCSAFLUSH, &raw_termios)
        .map_err(|error| format!("CVB: unable to enter raw terminal mode: {error}"))?;

    let result = run_pty(rcfile, service_client);

    if let Err(error) = termios::tcsetattr(stdin.as_fd(), SetArg::TCSAFLUSH, &original_termios) {
        eprintln!("CVB: unable to restore terminal settings: {error}");
    }

    result
}

fn run_pty(rcfile: &Path, mut service_client: Option<SessionClient>) -> Result<i32, String> {
    let (signal_read, signal_write) =
        pipe().map_err(|error| format!("CVB: unable to create signal pipe: {error}"))?;

    let (control_parent, control_child) = control_socketpair()?;

    set_nonblocking(&control_parent)?;

    unsafe {
        SIGWINCH_PIPE = Some(signal_write.as_raw_fd());

        signal::signal(Signal::SIGWINCH, SigHandler::Handler(handle_sigwinch))
            .map_err(|error| format!("CVB: unable to install SIGWINCH handler: {error}"))?;
    }

    let winsize = terminal_size()?;

    let skip_file = skip_file_path(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    );
    if let Some(path) = &skip_file {
        ensure_skip_file(path);
    }

    let result = unsafe { forkpty(Some(&winsize), None) }
        .map_err(|error| format!("CVB: unable to create PTY: {error}"))?;

    match result {
        ForkptyResult::Child => {
            // The registered clipboard session belongs to the parent proxy.
            // Close the fork-inherited descriptor before Bash starts.
            drop(service_client.take());

            unsafe {
                SIGWINCH_PIPE = None;

                signal::signal(Signal::SIGWINCH, SigHandler::SigDfl)
                    .map_err(|error| format!("CVB: unable to restore SIGWINCH handler: {error}"))?;
            }

            drop(signal_read);
            drop(signal_write);
            drop(control_parent);

            if let Err(error) = install_control_fd(control_child) {
                eprintln!("{error}");
                std::process::exit(127);
            }

            // Marks the shell as a session child whose descriptor 3 is the
            // control channel (`cvb repaste` talks to the proxy through it).
            // Safe: the forked child is single-threaded here.
            unsafe { std::env::set_var("CVB_CONTROL_FD", "3") };

            // Tell the Bash integration where the skip list lives. Left unset
            // when no config directory can be determined.
            match &skip_file {
                // Safe: the forked child is single-threaded here.
                Some(path) => unsafe { std::env::set_var("CVB_SKIP_FILE", path) },
                None => unsafe { std::env::remove_var("CVB_SKIP_FILE") },
            }

            unsafe {
                libc::setenv(c"PAGER".as_ptr(), c"cat".as_ptr(), 1);
                libc::setenv(c"GIT_PAGER".as_ptr(), c"cat".as_ptr(), 1);
                libc::setenv(c"SYSTEMD_PAGER".as_ptr(), c"cat".as_ptr(), 1);
            }

            let bash = CString::new("bash").unwrap();

            let rcfile_arg = match CString::new(rcfile.to_string_lossy().as_bytes()) {
                Ok(value) => value,
                Err(_) => {
                    eprintln!("CVB: rcfile path contains a NUL byte");
                    std::process::exit(127);
                }
            };

            let rcfile_option = CString::new("--rcfile").unwrap();
            let interactive = CString::new("-i").unwrap();

            let args = [
                bash.as_c_str(),
                rcfile_option.as_c_str(),
                rcfile_arg.as_c_str(),
                interactive.as_c_str(),
            ];

            match nix::unistd::execvp(&bash, &args) {
                Ok(never) => match never {},
                Err(error) => {
                    eprintln!("CVB: unable to exec Bash: {error}");
                    std::process::exit(127);
                }
            }
        }

        ForkptyResult::Parent { master, child } => {
            drop(control_child);

            let mut control = ControlChannel::new(control_parent);
            let sound = SoundPlayer::new();

            let result = proxy(
                &master,
                child,
                &signal_read,
                &mut control,
                winsize.ws_row,
                winsize.ws_col,
                sound.as_ref(),
                service_client.take(),
            );

            let restore_result = unsafe {
                SIGWINCH_PIPE = None;

                signal::signal(Signal::SIGWINCH, SigHandler::SigDfl)
                    .map_err(|error| format!("CVB: unable to restore SIGWINCH handler: {error}"))
            };

            let result = match (result, restore_result) {
                (Ok(()), Ok(_)) => Ok(()),
                (Err(proxy_error), Ok(_)) => Err(proxy_error),
                (Ok(()), Err(restore_error)) => Err(restore_error),
                (Err(proxy_error), Err(restore_error)) => {
                    Err(format!("{proxy_error}; additionally, {restore_error}"))
                }
            };

            if let Err(error) = result {
                return match terminate_and_reap_child(child) {
                    Ok(()) => Err(error),
                    Err(cleanup_error) => Err(format!("{error}; additionally, {cleanup_error}")),
                };
            }

            let status = waitpid(child, None)
                .map_err(|error| format!("CVB: unable to wait for child: {error}"))?;

            Ok(status_to_code(status))
        }
    }
}

/// Location of the skip list: `$XDG_CONFIG_HOME/cvb/skip`, falling back to
/// `~/.config/cvb/skip`. An empty `XDG_CONFIG_HOME` counts as unset.
fn skip_file_path(
    xdg_config_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<std::path::PathBuf> {
    let config_dir = xdg_config_home
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| home.map(|home| std::path::PathBuf::from(home).join(".config")))?;

    Some(config_dir.join("cvb").join("skip"))
}

/// Create the skip list with defaults on first use. Failure is not fatal:
/// without the file nothing is skipped.
fn ensure_skip_file(path: &Path) {
    if path.exists() {
        return;
    }

    if let Some(parent) = path.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        eprintln!(
            "CVB: unable to create config directory {}: {error}",
            parent.display()
        );
        return;
    }

    if let Err(error) = std::fs::write(path, DEFAULT_SKIP_LIST) {
        eprintln!(
            "CVB: unable to create skip list {}: {error}",
            path.display()
        );
    }
}

fn control_socketpair() -> Result<(OwnedFd, OwnedFd), String> {
    let mut fds = [0; 2];

    let result = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };

    if result == -1 {
        return Err(format!(
            "CVB: unable to create control socketpair: {}",
            io::Error::last_os_error()
        ));
    }

    let parent = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let child = unsafe { OwnedFd::from_raw_fd(fds[1]) };

    Ok((parent, child))
}

fn set_nonblocking(fd: &OwnedFd) -> Result<(), String> {
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };

    if flags == -1 {
        return Err(format!(
            "CVB: unable to read control socket flags: {}",
            io::Error::last_os_error()
        ));
    }

    let result = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };

    if result == -1 {
        return Err(format!(
            "CVB: unable to make control socket nonblocking: {}",
            io::Error::last_os_error()
        ));
    }

    Ok(())
}

fn install_control_fd(control: OwnedFd) -> Result<(), String> {
    let result = unsafe { libc::dup2(control.as_raw_fd(), CONTROL_FD) };

    if result == -1 {
        return Err(format!(
            "CVB: unable to install control channel on fd {CONTROL_FD}: {}",
            io::Error::last_os_error()
        ));
    }

    if control.as_raw_fd() != CONTROL_FD {
        drop(control);
    }

    Ok(())
}

fn write_to_master(master: &OwnedFd, data: &[u8]) -> Result<(), String> {
    let mut written = 0;
    while written < data.len() {
        match write(master.as_fd(), &data[written..]) {
            Ok(0) => {
                return Err("CVB: PTY write returned zero bytes".to_string());
            }
            Ok(count) => written += count,
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => {
                return Err(format!("CVB: PTY write failed: {error}"));
            }
        }
    }
    Ok(())
}

/// Tells the user, once per outage and cause, that output is not reaching the
/// clipboard. Clipboard failures are otherwise invisible: the capture is
/// still saved for `cvb repaste`, but nothing on screen says it was not
/// copied. A different cause is reported again, since its advice differs. A
/// successful publication ends the outage.
#[derive(Default)]
struct ClipboardOutage {
    reported: Option<OutageCause>,
    note: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutageCause {
    ServiceUnreachable,
    WriteRejected,
}

impl ClipboardOutage {
    /// cvb-service cannot be reached. Waiting captures are published once it
    /// is back, so they are not lost.
    fn service_unreachable(&mut self) {
        self.fail(
            OutageCause::ServiceUnreachable,
            "CVB: cvb-service is not running, so output is not being copied. \
It is copied once the service starts (systemctl --user start cvb.service)."
                .into(),
        );
    }

    /// The service answered but did not publish. That capture is not retried
    /// automatically; it stays available to `cvb repaste`.
    fn write_rejected(&mut self, error: &str) {
        let reason = if error.contains("unavailable") {
            "cvb-service has no Wayland clipboard connection".to_string()
        } else {
            error.to_string()
        };
        self.fail(OutageCause::WriteRejected, format!(
            "CVB: output was not copied: {reason}. Run `cvb repaste` once the clipboard works again."
        ));
    }

    fn fail(&mut self, cause: OutageCause, note: String) {
        if self.reported != Some(cause) {
            self.reported = Some(cause);
            self.note = Some(note);
        }
    }

    fn recovered(&mut self) {
        self.reported = None;
        self.note = None;
    }

    /// The note to show now, if any. Only called while the shell is reading
    /// input, so the note never lands inside a running program's screen.
    fn take_note(&mut self) -> Option<String> {
        self.note.take()
    }
}

#[cfg(test)]
mod screen_note_tests {
    #[test]
    fn notes_are_plain_text_for_the_screen_printer() {
        let mut outage = super::ClipboardOutage::default();
        outage.service_unreachable();
        let unreachable = outage.take_note().unwrap();
        outage.recovered();
        outage.write_rejected("CVB clipboard owner is unavailable");
        let rejected = outage.take_note().unwrap();

        for note in [
            super::CTRL_C_REPASTE_NOTE,
            super::BLOCK_BUSY_NOTE,
            unreachable.as_str(),
            rejected.as_str(),
        ] {
            assert!(!note.chars().any(char::is_control), "{note:?}");
            let screen = String::from_utf8(crate::patch::deliver::screen_bytes(note)).unwrap();
            assert!(!screen.contains("\\u{"), "{screen:?}");
        }
    }
}

#[cfg(test)]
mod clipboard_outage_tests {
    use super::ClipboardOutage;

    #[test]
    fn an_outage_is_reported_once_until_publication_recovers() {
        let mut outage = ClipboardOutage::default();

        outage.write_rejected("CVB clipboard owner is unavailable");
        let note = outage.take_note().unwrap();
        assert!(note.contains("no Wayland clipboard connection"), "{note}");
        assert!(note.contains("cvb repaste"), "{note}");

        outage.write_rejected("CVB clipboard owner is unavailable");
        assert!(outage.take_note().is_none());

        outage.recovered();
        outage.write_rejected("CVB clipboard owner is unavailable");
        assert!(outage.take_note().is_some());
    }

    #[test]
    fn a_new_cause_during_an_outage_is_reported_once() {
        let mut outage = ClipboardOutage::default();
        outage.write_rejected("CVB clipboard owner is unavailable");
        assert!(outage.take_note().is_some());

        outage.service_unreachable();
        let note = outage.take_note().unwrap();
        assert!(note.contains("cvb-service is not running"), "{note}");
        outage.service_unreachable();
        assert!(outage.take_note().is_none());
    }

    #[test]
    fn other_rejections_name_the_service_error() {
        let mut outage = ClipboardOutage::default();
        outage.write_rejected("CVB clipboard service is busy");
        assert!(
            outage
                .take_note()
                .unwrap()
                .contains("not copied: CVB clipboard service is busy")
        );
    }
}

/// Private key sequence bound (with `bind -x`) to cvb_control_ctrl_c_probe,
/// which reports whether Readline's edit line is empty.
const CTRL_C_PROBE: &[u8] = b"\x1b[9997~";
/// How long a held Ctrl+C waits for Readline's answer before it is forwarded
/// as an ordinary interrupt. Readline answers within milliseconds; this only
/// bounds the wait if the binding is missing.
const CTRL_C_PROBE_WAIT: Duration = Duration::from_millis(500);
// Notes are plain text: print_screen_text starts a fresh line, turns \n into
// \r\n and makes any other control character visible (so a \r would show as
// a literal `\u{d}`).
const CTRL_C_REPASTE_NOTE: &str = "CVB: copied the last output again";

/// Shown when a paste arrives while a pasted command block is still running.
const BLOCK_BUSY_NOTE: &str = "CVB: a pasted command block is still running; this paste was not used. \
Press Ctrl+C to cancel the block, or paste again when it has finished.";

/// The byte the terminal turns into SIGINT (normally Ctrl+C), or `None` when
/// interrupts are disabled.
fn interrupt_byte(master: &OwnedFd) -> Option<u8> {
    let interrupt = termios::tcgetattr(master.as_fd())
        .map(|settings| settings.control_chars[termios::SpecialCharacterIndices::VINTR as usize])
        .unwrap_or(0x03);
    // _POSIX_VDISABLE
    (interrupt != 0).then_some(interrupt)
}

fn forward_interrupt(master: &OwnedFd) -> Result<(), String> {
    if let Some(byte) = interrupt_byte(master) {
        write_to_master(master, &[byte])?;
    }
    Ok(())
}

/// A Ctrl+C held at the primary prompt after Readline answered that the line
/// is not empty. It must reach the shell while Readline is blocked reading
/// input: Bash cancels the line only when the interrupt breaks that read. A
/// SIGINT that lands earlier (inside the probe handler, or during the redraw
/// that follows it) is only flagged and acted on later, at a wrong moment.
/// So the interrupt waits until Readline has redrawn, the terminal has been
/// quiet briefly, and the shell process is sleeping; the deadline bounds the
/// wait in any case.
struct HeldInterrupt {
    deadline: Instant,
    last_output: Option<Instant>,
}

impl HeldInterrupt {
    const CHECK_INTERVAL: Duration = Duration::from_millis(5);
    const QUIET: Duration = Duration::from_millis(10);

    fn new(now: Instant) -> Self {
        Self {
            deadline: now + CTRL_C_PROBE_WAIT,
            last_output: None,
        }
    }

    fn output_seen(&mut self, now: Instant) {
        self.last_output = Some(now);
    }

    fn due(&self, now: Instant, shell: Pid) -> bool {
        now >= self.deadline
            || self.last_output.is_some_and(|output| {
                now.saturating_duration_since(output) >= Self::QUIET
                    && process_is_sleeping(shell.as_raw())
            })
    }
}

/// Whether a process is in an interruptible sleep (state `S` in
/// /proc/<pid>/stat), which for the shell at its prompt means Readline is
/// blocked reading input. Unknown counts as sleeping, so the caller never
/// waits on an unreadable file.
fn process_is_sleeping(pid: i32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return true;
    };
    // The command name may contain spaces and parentheses; the state follows
    // the last ')'.
    stat.rfind(')')
        .and_then(|end| stat[end + 1..].trim_start().chars().next())
        .is_none_or(|state| state == 'S')
}

/// Publishes the aggregated report of a finished or cancelled command block.
fn publish_command_block_report(
    block: &CommandBlockCapture,
    focused: bool,
    dispatch: &mut ClipboardDispatch,
) -> Result<(), String> {
    let rendered = render_command_block_report(block);
    let buffer = crate::clipboard::ClipboardBuffer::new(rendered).with_execution_summary(command_block_report_parts(block).0);
    retain_or_dispatch_capture(buffer, focused, dispatch)
}

/// What the proxy holds about a pasted patch between keystrokes.
struct PatchState {
    /// `CVB_PATCH_REVIEW=on`: a recognized patch waits for Ctrl+B twice.
    review_on: bool,
    review: Option<crate::patch::review::Review>,
    /// A failed patch whose non-matching hunks the user is placing.
    picker: Option<crate::patch::picker::Picker>,
}

impl PatchState {
    fn new() -> Self {
        Self {
            review_on: crate::patch::review::enabled(),
            review: None,
            picker: None,
        }
    }
}

/// Carries out what the paste recognizer decided, in order. With the review
/// gate on, a patch is shown and held instead of applied.
fn dispatch_paste_events(
    events: Vec<crate::patch::paste::PasteEvent>,
    master: &OwnedFd,
    child: Pid,
    stdout: &io::Stdout,
    screen_terminal: &mut vt100::Parser,
    state: &mut PatchState,
    command_block: &mut Option<CommandBlockCapture>,
    clipboard_dispatch: &mut ClipboardDispatch,
) -> Result<(), String> {
    use crate::patch::deliver;
    use crate::patch::paste::PasteEvent;

    for event in events {
        match event {
            PasteEvent::Forward(bytes) => {
                // Typed after a paste in the same read: it answers the review
                // or the picker.
                let bytes = gate_input(
                    state,
                    bytes,
                    master,
                    child,
                    stdout,
                    screen_terminal,
                    clipboard_dispatch,
                )?;
                if let Some(block) = command_block.as_mut()
                    && !block.cancelled
                    && interrupt_byte(master).is_some_and(|byte| bytes.contains(&byte))
                {
                    // Cancel before the interrupt reaches the shell, so no
                    // further line can follow it.
                    block.cancel();
                    debug_log(
                        "command_block_cancel_requested",
                        &format!(
                            "dispatched={} lines={}",
                            block.dispatched,
                            block.lines.len()
                        ),
                    );
                }
                if !bytes.is_empty() {
                    write_to_master(master, &bytes)?;
                }
            }
            PasteEvent::CommandBlock { body } => {
                // Defense in depth: no paste recognizer or input path may
                // promote a CVB execution report into an executable block.
                if crate::patch::report_paste::looks_like_command_block_report(&body) {
                    debug_log("clipboard_report_suppressed", "command-block boundary");
                    continue;
                }
                if command_block.is_some() {
                    // Never mix a second paste into the lines still waiting,
                    // and never let it reach the program that is running.
                    debug_log(
                        "command_block_paste_refused",
                        &format!("bytes={}", body.len()),
                    );
                    print_screen_text(BLOCK_BUSY_NOTE, stdout, screen_terminal)?;
                    continue;
                }
                let mut bytes = gate_input(
                    state,
                    body,
                    master,
                    child,
                    stdout,
                    screen_terminal,
                    clipboard_dispatch,
                )?;
                if bytes.is_empty() {
                    continue;
                }

                if !bytes.ends_with(b"\n") && !bytes.ends_with(b"\r") {
                    bytes.push(b'\n');
                }
                // Lines are written one at a time by the proxy loop, each when
                // the shell is reading input again.
                let block = CommandBlockCapture::new(&bytes);
                debug_log(
                    "command_block_queued",
                    &format!("lines={}", block.lines.len()),
                );
                *command_block = Some(block);
            }
            PasteEvent::Patch(text) if command_block.is_some() => {
                debug_log("patch_paste_refused", &format!("bytes={}", text.len()));
                print_screen_text(BLOCK_BUSY_NOTE, stdout, screen_terminal)?;
            }
            PasteEvent::Patch(text) => {
                debug_log(
                    "patch_paste",
                    &format!("bytes={} review={}", text.len(), state.review_on),
                );
                // A new patch replaces whatever was waiting.
                state.picker = None;
                if state.review_on {
                    match deliver::review_screen(&text) {
                        Ok(shown) => {
                            show_note(&shown, master, stdout, screen_terminal)?;
                            state.review = Some(crate::patch::review::Review::new(text));
                        }
                        Err(report) => {
                            present_patch_report(
                                &report,
                                master,
                                stdout,
                                screen_terminal,
                                clipboard_dispatch,
                            )?;
                        }
                    }
                } else {
                    apply_and_present(
                        &text,
                        state,
                        master,
                        child,
                        stdout,
                        screen_terminal,
                        clipboard_dispatch,
                    )?;
                }
            }
            PasteEvent::Reject(reason) => {
                debug_log("patch_paste_rejected", &format!("reason={reason:?}"));
                present_patch_report(
                    &deliver::rejection_text(reason),
                    master,
                    stdout,
                    screen_terminal,
                    clipboard_dispatch,
                )?;
            }
        }
    }
    Ok(())
}

/// Applies a patch and shows the result. A failure caused by hunks that do not
/// match opens the picker, whose first screen follows the report.
fn apply_and_present(
    text: &str,
    state: &mut PatchState,
    master: &OwnedFd,
    child: Pid,
    stdout: &io::Stdout,
    screen_terminal: &mut vt100::Parser,
    clipboard_dispatch: &mut ClipboardDispatch,
) -> Result<(), String> {
    let (report, picker) = crate::patch::deliver::apply_offering_picker(text, child.as_raw());
    present_patch_report(&report, master, stdout, screen_terminal, clipboard_dispatch)?;
    if let Some(picker) = picker {
        debug_log(
            "patch_picker_open",
            &format!("hunks={}", picker.hunk_count()),
        );
        let first_view = picker.first_view();
        let review_bundle = picker.review_bundle();
        state.picker = Some(picker);
        show_note(&first_view, master, stdout, screen_terminal)?;

        let buffer = crate::clipboard::ClipboardBuffer::new(review_bundle.into_bytes());
        let bytes = buffer.len();
        clipboard_dispatch.queue_ordered(buffer);
        debug_log("clipboard_review_bundle_queued", &format!("bytes={bytes}"));
    }
    Ok(())
}

/// Lets a patch waiting for review, or a picker, see the input first. Returns
/// what is left for the shell: everything when nothing is waiting, what follows
/// the key that answered otherwise, nothing while still waiting.
fn gate_input(
    state: &mut PatchState,
    bytes: Vec<u8>,
    master: &OwnedFd,
    child: Pid,
    stdout: &io::Stdout,
    screen_terminal: &mut vt100::Parser,
    clipboard_dispatch: &mut ClipboardDispatch,
) -> Result<Vec<u8>, String> {
    let bytes = review_input(
        state,
        bytes,
        master,
        child,
        stdout,
        screen_terminal,
        clipboard_dispatch,
    )?;
    if bytes.is_empty() {
        return Ok(bytes);
    }
    picker_input(
        state,
        bytes,
        master,
        child,
        stdout,
        screen_terminal,
        clipboard_dispatch,
    )
}

fn review_input(
    state: &mut PatchState,
    bytes: Vec<u8>,
    master: &OwnedFd,
    child: Pid,
    stdout: &io::Stdout,
    screen_terminal: &mut vt100::Parser,
    clipboard_dispatch: &mut ClipboardDispatch,
) -> Result<Vec<u8>, String> {
    use crate::patch::review::{ARMED_NOTE, CANCELLED_NOTE, Step};

    let Some(active) = state.review.as_mut() else {
        return Ok(bytes);
    };
    match active.feed(&bytes) {
        Step::Waiting { just_armed } => {
            if just_armed {
                show_note(ARMED_NOTE, master, stdout, screen_terminal)?;
            }
            Ok(Vec::new())
        }
        Step::Apply { text, rest } => {
            state.review = None;
            debug_log("patch_review_apply", &format!("bytes={}", text.len()));
            apply_and_present(
                &text,
                state,
                master,
                child,
                stdout,
                screen_terminal,
                clipboard_dispatch,
            )?;
            Ok(rest)
        }
        Step::Cancel { rest } => {
            state.review = None;
            debug_log("patch_review_cancel", "");
            show_note(CANCELLED_NOTE, master, stdout, screen_terminal)?;
            Ok(rest)
        }
    }
}

fn picker_input(
    state: &mut PatchState,
    bytes: Vec<u8>,
    master: &OwnedFd,
    child: Pid,
    stdout: &io::Stdout,
    screen_terminal: &mut vt100::Parser,
    clipboard_dispatch: &mut ClipboardDispatch,
) -> Result<Vec<u8>, String> {
    let Some(active) = state.picker.as_mut() else {
        return Ok(bytes);
    };
    let step = active.feed(&bytes);
    picker_step(
        state,
        step,
        master,
        child,
        stdout,
        screen_terminal,
        clipboard_dispatch,
    )
}

fn picker_step(
    state: &mut PatchState,
    step: crate::patch::picker::Step,
    master: &OwnedFd,
    child: Pid,
    stdout: &io::Stdout,
    screen_terminal: &mut vt100::Parser,
    clipboard_dispatch: &mut ClipboardDispatch,
) -> Result<Vec<u8>, String> {
    use crate::patch::deliver;
    use crate::patch::picker::{ARMED_NOTE, CANCELLED_NOTE, CONFIRM_NOTE, Step};

    match step {
        Step::Waiting { just_armed } => {
            if just_armed {
                show_note(ARMED_NOTE, master, stdout, screen_terminal)?;
            }
            Ok(Vec::new())
        }
        Step::Show(view) => {
            show_note(&view, master, stdout, screen_terminal)?;
            Ok(Vec::new())
        }
        Step::Confirm { view, patch } => {
            // Show what the corrected patch is, then what applying it would do.
            // The files must still be the ones the picker saw.
            let Some(expected) = state.picker.as_ref().map(|picker| picker.digests()) else {
                return Ok(Vec::new());
            };
            match deliver::preview_for_shell(&patch, child.as_raw(), &expected) {
                Ok(outcome) => {
                    let shown = format!("{view}{outcome}{CONFIRM_NOTE}\n");
                    show_note(&shown, master, stdout, screen_terminal)?;
                }
                Err(report) => {
                    // The corrected patch does not apply either: drop the picker.
                    state.picker = None;
                    debug_log("patch_picker_preview_failed", "");
                    let shown = format!(
                        "{view}CVB patch: the corrected patch does not apply either; nothing was changed.\n{report}"
                    );
                    present_patch_report(
                        &shown,
                        master,
                        stdout,
                        screen_terminal,
                        clipboard_dispatch,
                    )?;
                }
            }
            Ok(Vec::new())
        }
        Step::Apply { text, rest } => {
            let Some(expected) = state.picker.take().map(|picker| picker.digests()) else {
                return Ok(rest);
            };
            debug_log("patch_picker_apply", &format!("bytes={}", text.len()));
            // A correction that fails again does not reopen the picker: the
            // report is shown as it is. Files changed since the picker opened
            // are refused.
            let report = deliver::apply_for_shell(&text, child.as_raw(), &expected);
            present_patch_report(&report, master, stdout, screen_terminal, clipboard_dispatch)?;
            Ok(rest)
        }
        Step::Cancel { rest } => {
            state.picker = None;
            debug_log("patch_picker_cancel", "");
            show_note(CANCELLED_NOTE, master, stdout, screen_terminal)?;
            Ok(rest)
        }
    }
}

/// Prints text on the terminal (and in CVB's screen model) without copying it.
fn print_screen_text(
    text: &str,
    stdout: &io::Stdout,
    screen_terminal: &mut vt100::Parser,
) -> Result<(), String> {
    let screen = crate::patch::deliver::screen_bytes(text);
    screen_terminal.process(&screen);
    let mut stdout = stdout.lock();
    stdout
        .write_all(&screen)
        .and_then(|()| stdout.flush())
        .map_err(|error| format!("CVB: stdout write failed: {error}"))
}

/// Prints text for the user only, then has the shell redraw its prompt.
fn show_note(
    text: &str,
    master: &OwnedFd,
    stdout: &io::Stdout,
    screen_terminal: &mut vt100::Parser,
) -> Result<(), String> {
    print_screen_text(text, stdout, screen_terminal)?;
    write_to_master(master, crate::patch::deliver::REDRAW_SEQUENCE)
}

/// Shows the result of a pasted patch, copies it, and has the shell redraw its
/// prompt. The text never passes through the shell, so it is not part of any
/// command's transcript and leaves no history entry.
fn present_patch_report(
    text: &str,
    master: &OwnedFd,
    stdout: &io::Stdout,
    screen_terminal: &mut vt100::Parser,
    clipboard_dispatch: &mut ClipboardDispatch,
) -> Result<(), String> {
    print_screen_text(text, stdout, screen_terminal)?;

    let buffer = crate::clipboard::ClipboardBuffer::new(text.as_bytes().to_vec());
    clipboard_dispatch.queue(buffer);
    debug_log("clipboard_report_queued", &format!("bytes={}", text.len()));

    write_to_master(master, crate::patch::deliver::REDRAW_SEQUENCE)
}

/// Route a completed automatic capture into the publication queue. The
/// capture waits while the terminal is unfocused and is published when
/// confirmed focus arrives; the service admits each publication attempt
/// with fresh authorization.
fn retain_or_dispatch_capture(
    buffer: crate::clipboard::ClipboardBuffer,
    focused: bool,
    dispatch: &mut ClipboardDispatch,
) -> Result<(), String> {
    let bytes = buffer.len();
    dispatch.queue(buffer);

    if focused {
        debug_log("clipboard_dispatch_queued", &format!("bytes={bytes}"));
    } else {
        debug_log(
            "clipboard_dispatch_deferred",
            &format!("bytes={bytes} focused=false"),
        );
    }

    Ok(())
}

/// Queue a deliberate user publication — a repaste, the manual request, or
/// restored content the user explicitly asked for. Declaring explicit
/// intent is the statement that the user asked for this publication; the
/// service admits it under the explicit-intent policy of the authenticated
/// session, without focus evidence.
fn publish_explicit_capture(
    buffer: crate::clipboard::ClipboardBuffer,
    dispatch: &mut ClipboardDispatch,
) -> Result<(), String> {
    let bytes = buffer.len();
    dispatch.queue_explicit(buffer);
    debug_log("clipboard_explicit_queued", &format!("bytes={bytes}"));
    Ok(())
}

fn start_pending_clipboard_write(
    client: Option<&mut SessionClient>,
    dispatch: &mut ClipboardDispatch,
    focused: bool,
    pager: &mut Option<crate::clipboard::ChunkPager>,
    pager_intent: &mut crate::clipboard_ipc::PublicationIntent,
    stdin_fd: std::os::fd::BorrowedFd<'_>,
) -> Result<bool, String> {
    let Some(client) = client else {
        return Ok(false);
    };

    let registered = client.state() == ConnectionState::Registered;
    // A conditional recovery uses the same single-transfer IPC lane.
    if client.has_clipboard_transfer() {
        return Ok(false);
    }
    // An oversized deliberate action must reach the interactive pager even
    // without focus evidence; an automatic capture needs eligibility.
    let chunk_eligible = focused || dispatch.has_chunked_explicit_pending();
    if pager.is_none() && chunk_eligible && registered {
        if let Some((buffer, intent)) = dispatch.take_chunked_pending() {
            match crate::clipboard::ChunkPager::new(
                buffer,
                crate::clipboard::configured_copy_limit()
                    .min(crate::clipboard_ipc::MAX_TRANSFER_SIZE / 4 - 256),
                stdin_fd,
            ) {
                Ok(new_pager) => {
                    let first = new_pager.first_chunk();
                    debug_log(
                        "clipboard_chunk_pager_started",
                        &format!("parts_pending=true bytes={}", first.len()),
                    );
                    dispatch.queue_pager_chunk(first, intent);
                    *pager_intent = intent;
                    *pager = Some(new_pager);
                }
                Err((buffer, error)) => {
                    dispatch.queue_with_intent(buffer, intent);
                    dispatch.block_chunked_retry();
                    debug_log("clipboard_chunk_pager_failed", &error);
                    return Ok(false);
                }
            }
        }
    }

    // While the user is navigating a pager, ordinary captures wait in the
    // normal pending slot. They must not replace the currently published part.
    if pager.as_ref().is_some_and(|pager| !pager.is_publishing()) && !dispatch.has_pager_pending() {
        return Ok(false);
    }

    let Some((bytes, intent)) = dispatch.begin(focused, registered) else {
        return Ok(false);
    };

    if let Err(error) = client.start_clipboard_write(bytes, intent) {
        dispatch.transfer_failed();
        return Err(error);
    }

    Ok(true)
}

fn finish_chunk_pager(
    master: &OwnedFd,
    pager: &mut Option<crate::clipboard::ChunkPager>,
    completed: bool,
    shell_idle: bool,
) -> Result<(), String> {
    crate::clipboard::clear_chunk_status()?;
    drop(pager.take());
    if shell_idle {
        write_to_master(master, crate::patch::deliver::REDRAW_SEQUENCE)?;
    }
    debug_log(
        if completed {
            "clipboard_chunk_pager_completed"
        } else {
            "clipboard_chunk_pager_cancelled"
        },
        "",
    );
    Ok(())
}

fn handle_chunk_pager_action(
    master: &OwnedFd,
    action: crate::clipboard::ChunkPagerAction,
    pager: &mut Option<crate::clipboard::ChunkPager>,
    pager_intent: crate::clipboard_ipc::PublicationIntent,
    dispatch: &mut ClipboardDispatch,
    shell_idle: bool,
) -> Result<(), String> {
    match action {
        crate::clipboard::ChunkPagerAction::None => {}
        crate::clipboard::ChunkPagerAction::Publish(buffer) => {
            // Later parts keep the intent of the capture the pager is
            // publishing: a deliberate action stays explicit.
            dispatch.queue_pager_chunk(buffer, pager_intent);
        }
        crate::clipboard::ChunkPagerAction::Completed => {
            finish_chunk_pager(master, pager, true, shell_idle)?;
        }
        crate::clipboard::ChunkPagerAction::Cancelled => {
            finish_chunk_pager(master, pager, false, shell_idle)?;
        }
    }
    Ok(())
}

fn format_pager_status(summary: Option<CommandBlockSummary>, full: String, compact: String, cols: u16) -> String {
    let width = usize::from(cols.saturating_sub(1));
    if let Some(summary) = summary {
        let plain = summary.plain();
        if plain.len() + 3 + full.chars().count() <= width {
            format!("{} | {full}", summary.colored())
        } else {
            let counts = format!("{}P {}F {}I {}N", summary.passed, summary.failed, summary.incomplete, summary.not_started);
            if plain.len() + 3 + compact.len() <= width {
                format!("{} | {compact}", summary.colored())
            } else {
                format!("{counts} | {compact}").chars().take(width).collect()
            }
        }
    } else if full.chars().count() <= width {
        full
    } else {
        compact.chars().take(width).collect()
    }
}

fn show_chunk_pager_status(pager: &crate::clipboard::ChunkPager, cols: u16) -> Result<(), String> {
    let status = format_pager_status(pager.execution_summary(), pager.status_line(), pager.compact_status_line(), cols);
    eprint!("\r\x1b[2K{status}");
    std::io::stderr()
        .flush()
        .map_err(|error| format!("CVB: unable to update chunk status: {error}"))
}

#[cfg(test)]
mod execution_summary_tests {
    use super::*;

    #[test]
    fn summary_matches_report_and_keeps_report_plain() {
        let mut block = CommandBlockCapture::new(b"fi\n");
        assert!(block.next_line().is_some());
        block.line_completes(None, 2);
        let summary = command_block_report_parts(&block).0;
        assert_eq!(summary.plain(), "0 passed, 1 failed, 0 incomplete");
        let report = String::from_utf8(render_command_block_report(&block)).unwrap();
        assert!(report.ends_with(&format!("Command block: {}.\n", summary.plain())));
        assert!(!report.contains('\x1b'));
        assert!(summary.colored().contains("\x1b[31m1 failed\x1b[0m"));
    }

    #[test]
    fn pager_status_prioritizes_execution_and_fits_narrow_width() {
        let summary = CommandBlockSummary { passed: 2, failed: 1, incomplete: 0, not_started: 0 };
        let wide = format_pager_status(Some(summary), "2/4 navigate".into(), "2/4 Space/q".into(), 100);
        assert!(wide.starts_with(&summary.colored()));
        assert!(wide.ends_with("2/4 navigate"));
        let narrow = format_pager_status(Some(summary), "2/4 navigate".into(), "2/4 Space/q".into(), 30);
        assert!(narrow.starts_with("2P 1F 0I 0N"));
        assert!(narrow.chars().count() < 30);
        assert_eq!(format_pager_status(None, "2/4 navigate".into(), "2/4 Space/q".into(), 100), "2/4 navigate");
    }
}

fn fail_chunk_pager(
    master: &OwnedFd,
    pager: &mut Option<crate::clipboard::ChunkPager>,
    pager_intent: crate::clipboard_ipc::PublicationIntent,
    dispatch: &mut ClipboardDispatch,
    error: &str,
    shell_idle: bool,
) -> Result<(), String> {
    crate::clipboard::clear_chunk_status()?;
    if shell_idle {
        write_to_master(master, crate::patch::deliver::REDRAW_SEQUENCE)?;
    }
    if let Some(mut pager) = pager.take()
        && let Some(original) = pager.take_original()
    {
        dispatch.retain_failed_pager(original, pager_intent);
    }
    debug_log("clipboard_chunk_pager_failed", error);
    Ok(())
}

fn abort_chunk_pager_uncertain(
    master: &OwnedFd,
    pager: &mut Option<crate::clipboard::ChunkPager>,
    shell_idle: bool,
) -> Result<(), String> {
    if let Some(mut pager) = pager.take() {
        pager.abort_uncertain();
        crate::clipboard::clear_chunk_status()?;
        if shell_idle {
            write_to_master(master, crate::patch::deliver::REDRAW_SEQUENCE)?;
        }
        debug_log(
            "clipboard_chunk_pager_aborted",
            "IPC disconnected; current chunk publication outcome is uncertain",
        );
    }
    Ok(())
}

fn append_master_ipc_poll_fd<'fd>(
    poll_fds: &mut Vec<nix::poll::PollFd<'fd>>,
    ipc_fd: Option<(std::os::fd::BorrowedFd<'fd>, bool)>,
) {
    if let Some((ipc_fd, wants_write)) = ipc_fd {
        let mut events = nix::poll::PollFlags::POLLIN;
        if wants_write {
            events |= nix::poll::PollFlags::POLLOUT;
        }
        poll_fds.push(nix::poll::PollFd::new(ipc_fd, events));
    }
}

fn master_ipc_poll_timeout(
    now: Instant,
    client: Option<&SessionClient>,
    retry_at: Instant,
) -> Option<u16> {
    let deadline = match client {
        Some(client)
            if client.state() != ConnectionState::Registered || client.has_clipboard_transfer() =>
        {
            client.deadline()
        }
        Some(_) => return None,
        None => retry_at,
    };

    let remaining = deadline.saturating_duration_since(now);
    Some(remaining.as_millis().clamp(1, u16::MAX as u128) as u16)
}

fn schedule_master_reconnect(
    client: &mut Option<SessionClient>,
    backoff: &mut ReconnectBackoff,
    retry_at: &mut Instant,
    reason: &str,
) {
    let was_registered = client
        .as_ref()
        .is_some_and(|client| client.state() == ConnectionState::Registered);
    *client = None;
    let delay = backoff.next_delay();
    *retry_at = Instant::now() + delay;
    debug_log(
        "master_ipc_disconnected",
        &format!(
            "registered={was_registered} retry_ms={} reason={reason}",
            delay.as_millis()
        ),
    );
}

#[cfg(test)]
mod master_ipc_poll_tests {
    use super::{append_master_ipc_poll_fd, master_ipc_poll_timeout, schedule_master_reconnect};
    use crate::client::ipc::{ReconnectBackoff, SessionClient};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    #[test]
    fn persistent_hup_is_removed_from_the_next_proxy_poll_set() {
        let (ipc, peer) = UnixStream::pair().unwrap();
        drop(peer);

        let mut failed_poll = vec![nix::poll::PollFd::new(
            ipc.as_fd(),
            nix::poll::PollFlags::POLLIN,
        )];
        assert_eq!(nix::poll::poll(&mut failed_poll, Some(0u16)).unwrap(), 1);
        assert!(
            failed_poll[0]
                .revents()
                .unwrap()
                .intersects(nix::poll::PollFlags::POLLHUP),
            "closed IPC peer must produce persistent HUP readiness"
        );
        drop(failed_poll);

        // The production loop drops the failed SessionClient before rebuilding
        // its poll set. With no client, the failed descriptor must not be added.
        let (sentinel, _sentinel_peer) = UnixStream::pair().unwrap();
        let mut next_poll = vec![nix::poll::PollFd::new(
            sentinel.as_fd(),
            nix::poll::PollFlags::POLLIN,
        )];
        append_master_ipc_poll_fd(&mut next_poll, None);
        assert_eq!(next_poll.len(), 1, "failed IPC fd remained in poll set");

        let started = Instant::now();
        assert_eq!(nix::poll::poll(&mut next_poll, Some(25u16)).unwrap(), 0);
        assert!(
            started.elapsed() >= Duration::from_millis(20),
            "next poll returned immediately, suggesting persistent-HUP spin"
        );
    }

    #[test]
    fn reconnect_deadline_bounds_the_proxy_poll_wait() {
        let now = Instant::now();
        let retry_at = now + Duration::from_millis(37);

        assert_eq!(master_ipc_poll_timeout(now, None, retry_at), Some(37));
        assert_eq!(master_ipc_poll_timeout(retry_at, None, retry_at), Some(1));
    }

    #[test]
    fn master_ipc_failure_schedules_a_bounded_retry() {
        let started = Instant::now();
        let mut client: Option<SessionClient> = None;
        let mut backoff = ReconnectBackoff::default();
        let mut retry_at = started;

        schedule_master_reconnect(
            &mut client,
            &mut backoff,
            &mut retry_at,
            "simulated unavailable service",
        );

        assert!(client.is_none());
        assert!(retry_at > started);
        assert!(retry_at <= started + Duration::from_millis(301));
        assert_eq!(
            master_ipc_poll_timeout(started, None, retry_at),
            Some(retry_at.duration_since(started).as_millis() as u16)
        );
    }
}

fn proxy(
    master: &OwnedFd,
    child: Pid,
    signal_read: &OwnedFd,
    control: &mut ControlChannel,
    rows: u16,
    cols: u16,
    sound: Option<&SoundPlayer>,
    mut master_client: Option<SessionClient>,
) -> Result<(), String> {
    let stdin = io::stdin();
    let stdout = io::stdout();

    let mut buffer = [0u8; 8192];
    let mut signal_buffer = [0u8; 64];
    let mut rows = rows;
    let mut cols = cols;
    let mut screen_terminal = vt100::Parser::new(rows, cols, 1000);
    let bindings = keybind::load()?;
    let mut keyboard = HotkeyMonitor::new(bindings)?;
    let keybind_watcher = KeybindWatcher::new()?;
    let mut marker_scanner = MarkerScanner::new();
    let mut transcript = Transcript::default();
    let mut capture = CaptureState::default();
    let mut clipboard_dispatch = ClipboardDispatch::default();
    let mut restore_in_flight = false;
    let mut chunk_pager: Option<crate::clipboard::ChunkPager> = None;
    // The intent of the capture the pager is publishing; parts of a
    // deliberate action stay explicit.
    let mut chunk_pager_intent = crate::clipboard_ipc::PublicationIntent::Automatic;
    let mut commands = Vec::new();
    // Set by the SKIP marker: the finished command line consisted only of
    // commands from the skip list. Consumed by the next END marker.
    let mut skip_requested = false;
    // Both the shell command marker and matching control request are required
    // before replacing the command's own capture with the last copy.
    let mut repaste_command_pending = false;
    let mut repaste_request_confirmed = false;
    // cvb man is coordinated with the proxy for the same reason as repaste:
    // its own empty shell capture must not overwrite the requested clipboard.
    let mut man_command_pending = false;
    let mut man_request_confirmed = false;
    let mut man_request_buffer: Option<crate::clipboard::ClipboardBuffer> = None;
    let mut command_block: Option<CommandBlockCapture> = None;
    let mut execution_summary: Option<CommandBlockSummary> = None;
    let mut summary_pending = false;
    // The shell is reading input: READY (prompt hooks done) or CONT
    // (continuation prompt) arrived since the last START, END or line CVB
    // wrote for a pasted command block.
    let mut shell_reading = false;
    // The primary prompt is up: READY arrived and nothing has started since.
    // Unlike `shell_reading`, false at a continuation (PS2) prompt.
    let mut primary_prompt = false;
    // A Ctrl+C typed at the primary prompt, held until Readline answers the
    // probe (see CTRL_C_PROBE). Stdin is not read meanwhile, so later keys
    // keep their order behind it.
    let mut ctrl_c_probe: Option<Instant> = None;
    // Readline said the line is not empty; the held Ctrl+C goes to the shell
    // once Readline is waiting for input again (see HeldInterrupt).
    let mut ctrl_c_forward: Option<HeldInterrupt> = None;
    let mut ctrl_c_repaste_note = false;
    let mut clipboard_outage = ClipboardOutage::default();
    // Recognizes a patch pasted at an idle prompt (see src/patch/). Everything
    // else typed or pasted goes to the shell unchanged.
    let mut patch_input = crate::patch::input::PatchInput::new(crate::patch::deliver::enabled());
    let mut report_paste = crate::patch::report_paste::ReportPasteGuard::new();
    // The review gate (CVB_PATCH_REVIEW=on) and the failed-hunk picker.
    let mut patch_state = PatchState::new();
    // Which session answers the screen-capture hotkey (see src/focus.rs).
    let mut focus = crate::focus::FocusRegistry::new();
    let mut focus_watcher = focus.as_ref().and_then(|registry| {
        match registry.watch_changes() {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                debug_log("focus_watch_unavailable", &error.to_string());
                None
            }
        }
    });
    let mut focus_reports = crate::focus::ReportParser::default();
    let mut focus_mode = crate::focus::ModeWatcher::default();
    let mut master_backoff = ReconnectBackoff::default();
    let mut master_retry_at = Instant::now();
    if focus.is_some() {
        let mut out = stdout.lock();
        out.write_all(crate::focus::ENABLE)
            .and_then(|()| out.flush())
            .map_err(|error| format!("CVB: stdout write failed: {error}"))?;
    }
    debug_log(
        "proxy_start",
        &format!(
            "pid={} focus_selection={}",
            std::process::id(),
            focus.is_some()
        ),
    );

    // The CLI completes the initial master registration before entering the
    // PTY proxy. Record that already-established state here; the poll-loop
    // transition below only observes registrations completed after startup.
    if let Some(client) = master_client.as_ref()
        && client.state() == ConnectionState::Registered
    {
        debug_log(
            "master_ipc_registered",
            &format!("session_id={:?}", client.session_id()),
        );
    }

    let proxy_result = (|| -> Result<(), String> {
        loop {
            if let Some(block) = command_block.as_mut() {
                execution_summary = None;
                summary_pending = false;
                if shell_reading && let Some(line) = block.next_line() {
                    write_to_master(master, &line)?;
                    shell_reading = false;
                    primary_prompt = false;
                    debug_log(
                        "command_block_line_dispatched",
                        &format!(
                            "dispatched={} lines={}",
                            block.dispatched,
                            block.lines.len()
                        ),
                    );
                }
                // Ctrl+C while no line was in flight: nothing more will come
                // from the shell for this block, so report it now.
                if block.cancelled && block.done() {
                    debug_log(
                        "command_block_cancelled",
                        &format!(
                            "dispatched={} consumed={} lines={}",
                            block.dispatched,
                            block.consumed,
                            block.lines.len()
                        ),
                    );
                    execution_summary = Some(command_block_report_parts(block).0);
                    summary_pending = true;
                    publish_command_block_report(
                        block,
                        focus.as_ref().is_some_and(|focus| focus.may_publish()),
                        &mut clipboard_dispatch,
                    )?;
                    command_block = None;
                }
            }

            if ctrl_c_probe.is_some_and(|deadline| Instant::now() >= deadline) {
                // No answer from Readline (the binding is missing or the shell
                // is busy): behave like an ordinary Ctrl+C.
                ctrl_c_probe = None;
                debug_log("ctrl_c_probe_timeout", "forwarding the held interrupt");
                forward_interrupt(master)?;
            }
            if let Some(held) = ctrl_c_forward.as_ref()
                && held.due(Instant::now(), child)
            {
                ctrl_c_forward = None;
                debug_log("ctrl_c_forwarded", "line not empty");
                forward_interrupt(master)?;
            }

            if std::mem::take(&mut ctrl_c_repaste_note) {
                show_note(CTRL_C_REPASTE_NOTE, master, &stdout, &mut screen_terminal)?;
            }

            // Captures waiting while no service connection exists.
            if master_client.is_none() && clipboard_dispatch.has_pending() {
                clipboard_outage.service_unreachable();
            }
            if shell_reading
                && !capture.capturing
                && command_block.is_none()
                && chunk_pager.is_none()
                && let Some(note) = clipboard_outage.take_note()
            {
                debug_log("clipboard_outage_note", &note);
                show_note(&note, master, &stdout, &mut screen_terminal)?;
            }

            let now = Instant::now();
            if master_client.is_none() {
                // A restore whose transport outcome is uncertain is never
                // replayed after reconnect. Pending, unsent requests remain
                // eligible for a new authenticated connection.
                restore_in_flight = false;
            }
            if master_client.is_none() && now >= master_retry_at {
                match SessionClient::connect() {
                    Ok(client) => {
                        debug_log("master_ipc_connecting", "nonblocking registration started");
                        master_client = Some(client);
                    }
                    Err(error) => {
                        schedule_master_reconnect(
                            &mut master_client,
                            &mut master_backoff,
                            &mut master_retry_at,
                            &error,
                        );
                    }
                }
            }

            let deadline_failure = master_client
                .as_ref()
                .and_then(|client| client.check_deadline(now).err());
            if let Some(error) = deadline_failure {
                clipboard_dispatch.disconnected();
                if chunk_pager.is_some() {
                    abort_chunk_pager_uncertain(master, &mut chunk_pager, !capture.capturing)?;
                }
                schedule_master_reconnect(
                    &mut master_client,
                    &mut master_backoff,
                    &mut master_retry_at,
                    &error,
                );
            }

            // A suppressed paste requests recovery without blocking PTY input.
            // The owner, not the proxy, decides whether the selection is still
            // CVB's acknowledged report and safe to restore.
            if let Some(client) = master_client.as_mut()
                && client.state() == ConnectionState::Registered
                && !client.has_clipboard_transfer()
                && !restore_in_flight
                && let Some(digest) = crate::clipboard::take_restore_request()
            {
                match client.start_clipboard_restore(digest) {
                    Ok(()) => restore_in_flight = true,
                    Err(error) => debug_log("clipboard_restore_enqueue_failed", &error),
                }
            }

            if summary_pending && shell_reading && chunk_pager.is_none() {
                if let Some(summary) = execution_summary {
                    // Only locally generated counts and SGR codes enter this path.
                    // show_note escapes control characters from untrusted text.
                    let screen = format!("\r\n{}\r\n", summary.colored());
                    screen_terminal.process(screen.as_bytes());
                    {
                        let mut out = stdout.lock();
                        out.write_all(screen.as_bytes())
                            .and_then(|()| out.flush())
                            .map_err(|error| format!("CVB: stdout write failed: {error}"))?;
                    }
                    write_to_master(master, crate::patch::deliver::REDRAW_SEQUENCE)?;
                }
                summary_pending = false;
            }

            let focused = focus_reports.poll_timeout_ms(Instant::now()).is_none()
                && focus.as_ref().is_some_and(|focus| focus.may_publish());
            if let Err(error) = start_pending_clipboard_write(
                master_client.as_mut(),
                &mut clipboard_dispatch,
                focused,
                &mut chunk_pager,
                &mut chunk_pager_intent,
                stdin.as_fd(),
            ) {
                schedule_master_reconnect(
                    &mut master_client,
                    &mut master_backoff,
                    &mut master_retry_at,
                    &error,
                );
            }

            let keyboard_fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(keyboard.fd()) };
            let keybind_fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(keybind_watcher.fd()) };

            let stdin_poll_flags = if ctrl_c_probe.is_some()
                || ctrl_c_forward.is_some()
                || chunk_pager
                    .as_ref()
                    .is_some_and(|pager| pager.is_publishing())
            {
                nix::poll::PollFlags::empty()
            } else {
                nix::poll::PollFlags::POLLIN
            };
            let mut poll_fds = vec![
                nix::poll::PollFd::new(stdin.as_fd(), stdin_poll_flags),
                nix::poll::PollFd::new(master.as_fd(), nix::poll::PollFlags::POLLIN),
                nix::poll::PollFd::new(signal_read.as_fd(), nix::poll::PollFlags::POLLIN),
                nix::poll::PollFd::new(control.fd().as_fd(), nix::poll::PollFlags::POLLIN),
                nix::poll::PollFd::new(keyboard_fd, nix::poll::PollFlags::POLLIN),
                nix::poll::PollFd::new(keybind_fd, nix::poll::PollFlags::POLLIN),
            ];
            let ipc_fd = master_client.as_ref().map(|client| {
                (
                    unsafe { std::os::fd::BorrowedFd::borrow_raw(client.fd()) },
                    client.wants_write(),
                )
            });
            append_master_ipc_poll_fd(&mut poll_fds, ipc_fd);
            let focus_watch_index = focus_watcher.as_ref().map(|watcher| {
                let index = poll_fds.len();
                poll_fds.push(nix::poll::PollFd::new(
                    watcher.as_fd(),
                    nix::poll::PollFlags::POLLIN,
                ));
                index
            });
            // Only a locally focused session with deferred work needs a
            // fallback recheck if inotify is unavailable. Idle proxies and
            // unfocused sessions otherwise remain entirely event-driven.
            let focus_retry_timeout = (focus_watcher.is_none()
                && !focused
                && focus.as_ref().is_some_and(|focus| focus.is_focused())
                && (clipboard_dispatch.has_pending() || clipboard_dispatch.has_pager_pending()))
                .then_some(250u16);

            let ipc_timeout = master_ipc_poll_timeout(now, master_client.as_ref(), master_retry_at);
            let picker_timeout = patch_state
                .picker
                .as_ref()
                .and_then(|picker| picker.poll_timeout_ms(now));
            let focus_timeout = focus_reports.poll_timeout_ms(now);
            let chunk_pager_timeout = chunk_pager
                .as_ref()
                .and_then(|pager| pager.poll_timeout_ms(now));
            let ctrl_c_timeout = ctrl_c_probe
                .map(|deadline| {
                    let remaining = deadline.saturating_duration_since(now).as_millis();
                    remaining.min(u128::from(u16::MAX)) as u16
                })
                .or(ctrl_c_forward
                    .as_ref()
                    .map(|_| HeldInterrupt::CHECK_INTERVAL.as_millis() as u16));
            let poll_timeout = [
                ctrl_c_timeout,
                patch_input.poll_timeout_ms(now),
                report_paste.poll_timeout_ms(now),
                picker_timeout,
                focus_timeout,
                focus_retry_timeout,
                chunk_pager_timeout,
                ipc_timeout,
            ]
            .into_iter()
            .flatten()
            .min();

            match nix::poll::poll(&mut poll_fds, poll_timeout) {
                Ok(_) => {}
                Err(nix::errno::Errno::EINTR) => continue,
                Err(error) => return Err(format!("CVB: PTY poll failed: {error}")),
            }

            let picker_due = patch_state
                .picker
                .as_mut()
                .and_then(|picker| picker.flush_if_due(now));
            if let Some(step) = picker_due {
                let incoming = picker_step(
                    &mut patch_state,
                    step,
                    master,
                    child,
                    &stdout,
                    &mut screen_terminal,
                    &mut clipboard_dispatch,
                )?;
                if !incoming.is_empty() {
                    let events = patch_input.feed(&incoming, !capture.capturing, now);
                    dispatch_paste_events(
                        events,
                        master,
                        child,
                        &stdout,
                        &mut screen_terminal,
                        &mut patch_state,
                        &mut command_block,
                        &mut clipboard_dispatch,
                    )?;
                }
            }

            let stdin_events = poll_fds[0]
                .revents()
                .unwrap_or(nix::poll::PollFlags::empty());

            let master_events = poll_fds[1]
                .revents()
                .unwrap_or(nix::poll::PollFlags::empty());

            let signal_events = poll_fds[2]
                .revents()
                .unwrap_or(nix::poll::PollFlags::empty());

            let control_events = poll_fds[3]
                .revents()
                .unwrap_or(nix::poll::PollFlags::empty());

            let keyboard_events = poll_fds[4]
                .revents()
                .unwrap_or(nix::poll::PollFlags::empty());

            let keybind_events = poll_fds[5]
                .revents()
                .unwrap_or(nix::poll::PollFlags::empty());
            let ipc_events = if master_client.is_some() {
                poll_fds[6]
                    .revents()
                    .unwrap_or(nix::poll::PollFlags::empty())
            } else {
                nix::poll::PollFlags::empty()
            };

            let focus_watch_events = focus_watch_index
                .and_then(|index| poll_fds[index].revents())
                .unwrap_or(nix::poll::PollFlags::empty());
            drop(poll_fds);
            if !focus_watch_events.is_empty() {
                let failure = if focus_watch_events.intersects(
                    nix::poll::PollFlags::POLLERR
                        | nix::poll::PollFlags::POLLHUP
                        | nix::poll::PollFlags::POLLNVAL,
                ) {
                    Some("focus watcher descriptor failed".to_string())
                } else {
                    focus_watcher
                        .as_ref()
                        .and_then(|watcher| watcher.drain().err())
                        .map(|error| error.to_string())
                };
                if let Some(error) = failure {
                    debug_log("focus_watch_unavailable", &error);
                    focus_watcher = None;
                }
                // The next loop evaluates may_publish() again. No registry
                // event by itself admits a clipboard write.
            }

            for (name, events) in [
                ("stdin", stdin_events),
                ("PTY master", master_events),
                ("signal pipe", signal_events),
                ("control socket", control_events),
                ("keyboard monitor", keyboard_events),
                ("keybind watcher", keybind_events),
            ] {
                if events.contains(nix::poll::PollFlags::POLLNVAL) {
                    return Err(format!("CVB: {name} descriptor became invalid (POLLNVAL)"));
                }
            }

            // The cvb repaste child waits for this response before exiting.
            // Service the control socket before PTY output so the request is
            // acknowledged before Bash can emit the command's END marker. The
            // ordered COMMAND marker supplies the matching shell-side identity.
            if control_events.intersects(
                nix::poll::PollFlags::POLLIN
                    | nix::poll::PollFlags::POLLHUP
                    | nix::poll::PollFlags::POLLERR,
            ) {
                for message in control.receive()? {
                    handle_control_message(
                        message,
                        control,
                        &mut transcript,
                        &mut repaste_request_confirmed,
                        &mut man_request_confirmed,
                        &mut man_request_buffer,
                    )?;
                }

                if control_events.contains(nix::poll::PollFlags::POLLERR) {
                    return Err(format!("CVB: control socket failed: {:?}", control_events));
                }

                if control_events.contains(nix::poll::PollFlags::POLLHUP) {
                    break;
                }
            }

            if keybind_events.contains(nix::poll::PollFlags::POLLIN) && keybind_watcher.changed()? {
                match keybind::load() {
                    Ok(bindings) => keyboard.set_bindings(bindings),
                    Err(error) => eprintln!("{error}"),
                }
            }

            if keybind_events
                .intersects(nix::poll::PollFlags::POLLERR | nix::poll::PollFlags::POLLHUP)
            {
                return Err(format!("CVB: keybind watcher failed: {:?}", keybind_events));
            }

            if signal_events.contains(nix::poll::PollFlags::POLLIN) {
                let count = loop {
                    match read(signal_read.as_fd(), &mut signal_buffer) {
                        Ok(count) => break count,
                        Err(nix::errno::Errno::EINTR) => continue,
                        Err(error) => {
                            return Err(format!("CVB: signal pipe read failed: {error}"));
                        }
                    }
                };

                if count == 0 {
                    return Err("CVB: signal pipe closed unexpectedly".to_string());
                }

                let winsize = resize_pty(master, child)?;
                rows = winsize.ws_row;
                cols = winsize.ws_col;
                screen_terminal
                    .screen_mut()
                    .set_size(winsize.ws_row, winsize.ws_col);
                if let Some(pager) = chunk_pager.as_ref() {
                    show_chunk_pager_status(pager, cols)?;
                }
            }
            if signal_events
                .intersects(nix::poll::PollFlags::POLLERR | nix::poll::PollFlags::POLLHUP)
            {
                return Err(format!("CVB: signal pipe failed: {:?}", signal_events));
            }

            if keyboard_events.contains(nix::poll::PollFlags::POLLIN) && keyboard.poll()? {
                // Every session sees the key press; only the one whose terminal
                // was focused last answers it.
                if focus.as_ref().is_none_or(|focus| focus.answers_hotkey()) {
                    let captured = capture_screen(&mut screen_terminal)?;
                    debug_log(
                        "clipboard_screenshot_queued",
                        &format!("bytes={}", captured.len()),
                    );
                    clipboard_dispatch.queue_screenshot(captured);

                    if let Some(sound) = sound {
                        sound.play("screen-capture");
                    }
                } else {
                    debug_log("hotkey_ignored", "another session was focused last");
                }
            }
            if keyboard_events
                .intersects(nix::poll::PollFlags::POLLERR | nix::poll::PollFlags::POLLHUP)
            {
                return Err(format!(
                    "CVB: keyboard monitor failed: {:?}",
                    keyboard_events
                ));
            }

            let mut expired_focus_prefix = None;
            if stdin_events.contains(nix::poll::PollFlags::POLLIN) {
                // While the pager is active, read exactly one byte. This keeps
                // keys typed after Space/q in the terminal queue so they return
                // through the normal shell input pipeline after the pager exits.
                let input_buffer: &mut [u8] = if chunk_pager.is_some() {
                    &mut buffer[..1]
                } else {
                    &mut buffer
                };
                let count = loop {
                    match read(stdin.as_fd(), input_buffer) {
                        Ok(count) => break count,
                        Err(nix::errno::Errno::EINTR) => continue,
                        Err(error) => {
                            return Err(format!("CVB: stdin read failed: {error}"));
                        }
                    }
                };

                if count == 0 {
                    break;
                }

                // A paste only counts as a patch when the shell is at a prompt: not
                // while a command (an editor, `cat`, ssh) is running.
                let idle = !capture.capturing;
                // Focus reports are for CVB, not for the shell or the picker.
                let typed = match focus.as_mut() {
                    Some(focus) => {
                        let (typed, reports, expired) =
                            focus_reports.feed_before_timeout(&buffer[..count], Instant::now());
                        expired_focus_prefix = Some(expired);
                        for report in reports {
                            debug_log("focus_report", &format!("{report:?}"));
                            focus.handle(report);

                            if report == crate::focus::FocusEvent::In {
                                // Confirmed focus: pending automatic output
                                // and the interactive pager may resume.
                                clipboard_dispatch.retry_chunked();
                            }
                        }
                        typed
                    }
                    None => buffer[..count].to_vec(),
                };
                // Ctrl+C alone at the empty primary prompt copies the last
                // output again. Whether the line is empty is Readline's to
                // say: hold the byte and ask (the answer is a marker).
                let typed = if chunk_pager.is_none()
                    && patch_state.review.is_none()
                    && patch_state.picker.is_none()
                    && primary_prompt
                    && !capture.capturing
                    && command_block.is_none()
                    && interrupt_byte(master).is_some_and(|byte| typed == [byte])
                    && crate::clipboard::last_copy().is_some()
                {
                    write_to_master(master, CTRL_C_PROBE)?;
                    ctrl_c_probe = Some(Instant::now() + CTRL_C_PROBE_WAIT);
                    debug_log("ctrl_c_probe_sent", "");
                    Vec::new()
                } else {
                    typed
                };
                if let Some(pager) = chunk_pager.as_mut() {
                    let action = pager.feed_input(&typed, Instant::now());
                    handle_chunk_pager_action(
                        master,
                        action,
                        &mut chunk_pager,
                        chunk_pager_intent,
                        &mut clipboard_dispatch,
                        !capture.capturing,
                    )?;
                } else {
                    // A patch waiting for review, or a picker, sees the input first.
                    let incoming = if typed.is_empty() {
                        Vec::new()
                    } else {
                        gate_input(
                            &mut patch_state,
                            typed,
                            master,
                            child,
                            &stdout,
                            &mut screen_terminal,
                            &mut clipboard_dispatch,
                        )?
                    };
                    if !incoming.is_empty() {
                        let (guarded, suppressed) = report_paste.feed(&incoming, Instant::now());
                        if suppressed {
                            debug_log("clipboard_report_suppressed", "owned or report-shaped paste");
                        }
                        if !guarded.is_empty() {
                            let events = patch_input.feed(&guarded, idle, Instant::now());
                            dispatch_paste_events(
                                events,
                                master,
                                child,
                                &stdout,
                                &mut screen_terminal,
                                &mut patch_state,
                                &mut command_block,
                                &mut clipboard_dispatch,
                            )?;
                        }
                    }
                }
            } else if stdin_events
                .intersects(nix::poll::PollFlags::POLLHUP | nix::poll::PollFlags::POLLERR)
            {
                break;
            }

            // Process readable stdin before expiring an ambiguous focus-report
            // prefix. The final report byte may already be waiting even when
            // poll() returns after the prefix deadline.
            let now = Instant::now();
            let focus_prefix =
                expired_focus_prefix.unwrap_or_else(|| focus_reports.flush_if_due(now));
            if !focus_prefix.is_empty() {
                if let Some(pager) = chunk_pager.as_mut() {
                    let action = pager.feed_input(&focus_prefix, now);
                    handle_chunk_pager_action(
                        master,
                        action,
                        &mut chunk_pager,
                        chunk_pager_intent,
                        &mut clipboard_dispatch,
                        !capture.capturing,
                    )?;
                } else {
                    // A focus-report prefix may expire in the middle of a
                    // bracketed paste. Keep all stdin paths behind the same
                    // report guard; otherwise a deferred prefix can bypass
                    // self-report suppression and reach Bash.
                    let (guarded, suppressed) = report_paste.feed(&focus_prefix, now);
                    if suppressed {
                        debug_log("clipboard_report_suppressed", "focus-prefix path");
                    }
                    if !guarded.is_empty() {
                        let events = patch_input.feed(&guarded, !capture.capturing, now);
                        dispatch_paste_events(
                            events,
                            master,
                            child,
                            &stdout,
                            &mut screen_terminal,
                            &mut patch_state,
                            &mut command_block,
                            &mut clipboard_dispatch,
                        )?;
                    }
                }
            }

            // Observe readable terminal focus reports before advancing IPC.
            let mut ipc_failure = None;
            if let Some(client) = master_client.as_mut() {
                let was_registered = client.state() == ConnectionState::Registered;
                let mut failure = None;

                if ipc_events.contains(nix::poll::PollFlags::POLLNVAL) {
                    failure = Some("master IPC descriptor became invalid (POLLNVAL)".to_string());
                } else {
                    if ipc_events.intersects(
                        nix::poll::PollFlags::POLLOUT
                            | nix::poll::PollFlags::POLLERR
                            | nix::poll::PollFlags::POLLHUP,
                    ) && (client.wants_write() || client.state() == ConnectionState::Connecting)
                    {
                        if let Err(error) = client.on_writable(Instant::now()) {
                            failure = Some(error);
                        }
                    }

                    if failure.is_none() && ipc_events.contains(nix::poll::PollFlags::POLLIN) {
                        if let Err(error) = client.on_readable(Instant::now()) {
                            failure = Some(error);
                        } else if let Some(result) = client.take_clipboard_result() {
                            if restore_in_flight {
                                restore_in_flight = false;
                                match result {
                                    Ok(ClipboardResult::Restore) => {
                                        debug_log(
                                            "clipboard_report_recovered",
                                            "conditional recovery completed",
                                        );
                                    }
                                    Ok(_) => debug_log(
                                        "clipboard_restore_unexpected",
                                        "unexpected clipboard response",
                                    ),
                                    Err(error) => debug_log("clipboard_restore_failed", &error),
                                }
                            } else {
                                let pager_write = clipboard_dispatch.in_flight_is_pager();
                                let ordered_write = clipboard_dispatch.in_flight_is_ordered();
                                match clipboard_dispatch.complete(result) {
                                    Ok(()) => {
                                        clipboard_outage.recovered();
                                        debug_log(
                                            "clipboard_dispatch_acknowledged",
                                            "native clipboard write completed",
                                        );
                                        if ordered_write
                                            && !clipboard_dispatch.has_ordered_pending()
                                        {
                                            show_note(
                                                "CVB: all candidate comparisons copied",
                                                master,
                                                &stdout,
                                                &mut screen_terminal,
                                            )?;
                                        }
                                        if pager_write && let Some(pager) = chunk_pager.as_mut() {
                                            pager.mark_published();
                                            show_chunk_pager_status(pager, cols)?;
                                            let action = pager.process_buffered(Instant::now());
                                            handle_chunk_pager_action(
                                                master,
                                                action,
                                                &mut chunk_pager,
                                                chunk_pager_intent,
                                                &mut clipboard_dispatch,
                                                !capture.capturing,
                                            )?;
                                        }
                                    }
                                    Err(error) => {
                                        // A valid clipboard response such as
                                        // STATUS_UNAVAILABLE is an operation-level
                                        // failure, not a broken session transport.
                                        // Keep the authenticated session alive.
                                        debug_log(
                                            "clipboard_dispatch_failed",
                                            &format!("clipboard write rejected: {error}"),
                                        );
                                        if !pager_write {
                                            clipboard_outage.write_rejected(&error);
                                        }
                                        if pager_write {
                                            fail_chunk_pager(
                                                master,
                                                &mut chunk_pager,
                                                chunk_pager_intent,
                                                &mut clipboard_dispatch,
                                                &error,
                                                !capture.capturing,
                                            )?;
                                        }
                                    }
                                }
                            }
                        }
                    }

                    if failure.is_none()
                        && ipc_events.intersects(
                            nix::poll::PollFlags::POLLERR | nix::poll::PollFlags::POLLHUP,
                        )
                    {
                        failure = Some(format!("master IPC socket closed: {ipc_events:?}"));
                    }

                    if failure.is_none()
                        && let Err(error) = client.check_deadline(Instant::now())
                    {
                        failure = Some(error);
                    }
                }

                if failure.is_none()
                    && !was_registered
                    && client.state() == ConnectionState::Registered
                {
                    master_backoff.reset();
                    debug_log(
                        "master_ipc_registered",
                        &format!("session_id={:?}", client.session_id()),
                    );
                }

                if let Some(error) = failure {
                    ipc_failure = Some(error);
                }
            }

            if let Some(error) = ipc_failure {
                let pager_was_active = chunk_pager.is_some();
                clipboard_dispatch.disconnected();
                if pager_was_active {
                    abort_chunk_pager_uncertain(master, &mut chunk_pager, !capture.capturing)?;
                }
                schedule_master_reconnect(
                    &mut master_client,
                    &mut master_backoff,
                    &mut master_retry_at,
                    &error,
                );
            }

            // Consume bytes reported readable by poll() before expiring a paste.
            // The closing marker may already be queued when the paste deadline
            // passes; feeding it first lets the recognizer complete the block.
            let now = Instant::now();
            let (guard_due, suppressed) = if chunk_pager.is_none() {
                report_paste.flush_if_due(now)
            } else {
                (Vec::new(), false)
            };
            if suppressed {
                debug_log("clipboard_report_suppressed", "service recovery requested");
            }
            if !guard_due.is_empty() {
                let events = patch_input.feed(&guard_due, !capture.capturing, now);
                dispatch_paste_events(
                    events,
                    master,
                    child,
                    &stdout,
                    &mut screen_terminal,
                    &mut patch_state,
                    &mut command_block,
                    &mut clipboard_dispatch,
                )?;
            }
            let paste_due = if chunk_pager.is_none() {
                patch_input.flush_if_due(now)
            } else {
                Vec::new()
            };
            if !paste_due.is_empty() {
                dispatch_paste_events(
                    paste_due,
                    master,
                    child,
                    &stdout,
                    &mut screen_terminal,
                    &mut patch_state,
                    &mut command_block,
                    &mut clipboard_dispatch,
                )?;
            }

            if let Some(pager) = chunk_pager.as_mut() {
                let action = pager.expire_input(now);
                handle_chunk_pager_action(
                    master,
                    action,
                    &mut chunk_pager,
                    chunk_pager_intent,
                    &mut clipboard_dispatch,
                    !capture.capturing,
                )?;
            }

            if master_events.intersects(
                nix::poll::PollFlags::POLLIN
                    | nix::poll::PollFlags::POLLHUP
                    | nix::poll::PollFlags::POLLERR,
            ) {
                let count = loop {
                    match read(master.as_fd(), &mut buffer) {
                        Ok(count) => break count,
                        Err(nix::errno::Errno::EINTR) => continue,
                        Err(nix::errno::Errno::EIO) => break 0,
                        Err(error) => {
                            return Err(format!("CVB: PTY read failed: {error}"));
                        }
                    }
                };

                if count == 0 {
                    break;
                }

                let output = &buffer[..count];

                screen_terminal.process(output);

                let mut stdout = stdout.lock();

                stdout
                    .write_all(output)
                    .map_err(|error| format!("CVB: stdout write failed: {error}"))?;

                // A program that leaves the screen may switch focus reports off.
                if let Some(focus) = focus.as_mut()
                    && focus_mode.mentions_mode(output)
                {
                    focus.invalidate();
                    stdout
                        .write_all(crate::focus::ENABLE)
                        .map_err(|error| format!("CVB: stdout write failed: {error}"))?;
                }

                let events = marker_scanner.process(output);

                for event in events {
                    match event {
                        MarkerEvent::Data(output) => {
                            capture_terminal_output(&mut capture, &mut transcript, &output);
                            if !output.is_empty()
                                && let Some(held) = ctrl_c_forward.as_mut()
                            {
                                held.output_seen(Instant::now());
                            }
                        }

                        MarkerEvent::Pathop => {
                            let capturing_before = capture.capturing;

                            debug_log(
                                "marker_pathop",
                                &format!(
                                    "capturing_before={capturing_before} \
                                 capture_preserved=true"
                                ),
                            );
                        }

                        MarkerEvent::Skip => {
                            skip_requested = capture.capturing;

                            debug_log("marker_skip", &format!("skip_requested={skip_requested}"));
                        }

                        MarkerEvent::Ready => {
                            shell_reading = true;
                            primary_prompt = true;
                        }

                        MarkerEvent::CtrlC { empty } => {
                            if ctrl_c_probe.take().is_none() {
                                continue;
                            }
                            debug_log("ctrl_c_probe_answer", &format!("empty={empty}"));
                            match crate::clipboard::last_copy() {
                                Some(last) if empty => {
                                    debug_log("ctrl_c_repaste", &format!("bytes={}", last.len()));
                                    // A deliberate repaste: explicit intent, no
                                    // focus evidence required.
                                    publish_explicit_capture(last, &mut clipboard_dispatch)?;
                                    ctrl_c_repaste_note = true;
                                }
                                _ => {
                                    ctrl_c_forward = Some(HeldInterrupt::new(Instant::now()));
                                }
                            }
                        }

                        MarkerEvent::Continue => {
                            shell_reading = true;
                            primary_prompt = false;
                            if let Some(block) = command_block.as_mut() {
                                block.line_continues();
                                debug_log(
                                    "command_block_continue",
                                    &format!(
                                        "consumed={} lines={}",
                                        block.consumed,
                                        block.lines.len()
                                    ),
                                );
                                if block.done() {
                                    // The paste ended inside a compound command.
                                    execution_summary = Some(command_block_report_parts(block).0);
                                    summary_pending = true;
                                    let rendered = render_command_block_report(block);
                                    let buffer = crate::clipboard::ClipboardBuffer::new(rendered).with_execution_summary(command_block_report_parts(block).0);
                                    retain_or_dispatch_capture(
                                        buffer,
                                        focus.as_ref().is_some_and(|focus| focus.may_publish()),
                                        &mut clipboard_dispatch,
                                    )?;
                                    command_block = None;
                                }
                            }
                        }

                        MarkerEvent::Command(command) => {
                            if capture.capturing {
                                // The shell emits COMMAND from its DEBUG trap before
                                // executing the command, so identify repaste here rather
                                // than racing its control-socket request against END.
                                match command.trim() {
                                    "cvb repaste" => repaste_command_pending = true,
                                    "cvb man" => man_command_pending = true,
                                    _ => {}
                                }
                                commands.push(command);
                            }
                        }

                        MarkerEvent::Start => {
                            shell_reading = false;
                            primary_prompt = false;
                            if let Some(block) = command_block.as_mut() {
                                block.command_started();
                            }
                            let capturing_before = capture.capturing;
                            skip_requested = false;
                            capture.start();
                            commands.clear();

                            debug_log(
                                "marker_start",
                                &format!(
                                    "capturing_before={capturing_before} capturing_after={}",
                                    capture.capturing
                                ),
                            );
                        }

                        MarkerEvent::End(status) => {
                            shell_reading = false;
                            primary_prompt = false;
                            let capturing_before = capture.capturing;
                            let skip_listed = std::mem::take(&mut skip_requested);
                            let repaste = take_repaste_request(
                                &mut repaste_command_pending,
                                &mut repaste_request_confirmed,
                            );
                            let manual = take_repaste_request(
                                &mut man_command_pending,
                                &mut man_request_confirmed,
                            );

                            if !capturing_before {
                                // Repaste commonly produces no shell output, so its
                                // marker-end event reaches this branch. Handle it before
                                // the ordinary no-capture command-block accounting.
                                if repaste || manual {
                                    let requested_buffer = if repaste {
                                        crate::clipboard::last_copy()
                                    } else {
                                        man_request_buffer.take()
                                    };
                                    let block_finished = if let Some(block) = command_block.as_mut()
                                    {
                                        block.line_completes_ignored();
                                        block.done()
                                    } else {
                                        false
                                    };

                                    if block_finished {
                                        if let Some(block) = command_block.as_ref()
                                            && !block.results.is_empty()
                                        {
                                            notify_command_block_completion(
                                                block,
                                                focus
                                                    .as_ref()
                                                    .is_some_and(|focus| !focus.is_focused()),
                                                sound,
                                            );
                                            execution_summary = Some(command_block_report_parts(block).0);
                                            summary_pending = true;
                                            let rendered = render_command_block_report(block);
                                            let buffer =
                                                crate::clipboard::ClipboardBuffer::new(rendered).with_execution_summary(command_block_report_parts(block).0);
                                            retain_or_dispatch_capture(
                                                buffer,
                                                focus
                                                    .as_ref()
                                                    .is_some_and(|focus| focus.may_publish()),
                                                &mut clipboard_dispatch,
                                            )?;
                                        }
                                        command_block = None;
                                    }

                                    if let Some(buffer) = requested_buffer {
                                        let bytes = buffer.len();
                                        debug_log(
                                            if repaste { "repaste" } else { "manual_publish" },
                                            &format!("bytes={bytes}"),
                                        );
                                        // A deliberate request from the session
                                        // user: explicit intent, no focus
                                        // evidence required.
                                        publish_explicit_capture(
                                            buffer,
                                            &mut clipboard_dispatch,
                                        )?;
                                    }
                                    transcript = Transcript::default();
                                    commands.clear();
                                    continue;
                                }

                                debug_log(
                                    "marker_end_no_capture",
                                    &format!(
                                        "capturing_before={capturing_before} capturing_after={}",
                                        capture.capturing
                                    ),
                                );
                                // A pasted line the shell finished without running
                                // a command (blank, comment, syntax error) still
                                // counts as read.
                                if let Some(block) = command_block.as_mut() {
                                    block.line_completes(None, status);
                                    if block.done() {
                                        notify_command_block_completion(
                                            block,
                                            focus.as_ref().is_some_and(|focus| !focus.is_focused()),
                                            sound,
                                        );
                                        execution_summary = Some(command_block_report_parts(block).0);
                                        summary_pending = true;
                                        let rendered = render_command_block_report(block);
                                        let buffer =
                                            crate::clipboard::ClipboardBuffer::new(rendered).with_execution_summary(command_block_report_parts(block).0);
                                        retain_or_dispatch_capture(
                                            buffer,
                                            focus.as_ref().is_some_and(|focus| focus.may_publish()),
                                            &mut clipboard_dispatch,
                                        )?;
                                        command_block = None;
                                    }
                                }
                                continue;
                            }

                            let _captured = capture.end();

                            // Repaste is an internal clipboard operation. If it was
                            // issued as part of a bracketed paste, consume its source
                            // line without adding its empty output to the command report.
                            // When it is the final line, publish any earlier block report
                            // first and the restored clipboard last.
                            if repaste || manual {
                                // Snapshot before a completed block report can update LAST_COPY.
                                let requested_buffer = if repaste {
                                    crate::clipboard::last_copy()
                                } else {
                                    man_request_buffer.take()
                                };
                                let block_finished = if let Some(block) = command_block.as_mut() {
                                    block.line_completes_ignored();
                                    block.done()
                                } else {
                                    false
                                };

                                if block_finished {
                                    if let Some(block) = command_block.as_ref()
                                        && !block.results.is_empty()
                                    {
                                        notify_command_block_completion(
                                            block,
                                            focus.as_ref().is_some_and(|focus| !focus.is_focused()),
                                            sound,
                                        );
                                        execution_summary = Some(command_block_report_parts(block).0);
                                        summary_pending = true;
                                        let rendered = render_command_block_report(block);
                                        let buffer =
                                            crate::clipboard::ClipboardBuffer::new(rendered).with_execution_summary(command_block_report_parts(block).0);
                                        retain_or_dispatch_capture(
                                            buffer,
                                            focus.as_ref().is_some_and(|focus| focus.may_publish()),
                                            &mut clipboard_dispatch,
                                        )?;
                                    }
                                    command_block = None;
                                }

                                if let Some(buffer) = requested_buffer {
                                    let bytes = buffer.len();
                                    debug_log(
                                        if repaste { "repaste" } else { "manual_publish" },
                                        &format!("bytes={bytes}"),
                                    );
                                    // A deliberate request from the session
                                    // user: explicit intent, no focus
                                    // evidence required.
                                    publish_explicit_capture(
                                        buffer,
                                        &mut clipboard_dispatch,
                                    )?;
                                }
                                transcript = Transcript::default();
                                commands.clear();
                                continue;
                            }

                            if let Some(block) = command_block.as_mut() {
                                let rendered =
                                    render_transcript(&transcript, rows, cols, status, &commands);
                                block.line_completes(Some((status, rendered)), status);
                                debug_log(
                                    "command_block_result",
                                    &format!(
                                        "consumed={} lines={} results={} status={status} skip_listed={skip_listed}",
                                        block.consumed,
                                        block.lines.len(),
                                        block.results.len()
                                    ),
                                );

                                if block.done() {
                                    notify_command_block_completion(
                                        block,
                                        focus.as_ref().is_some_and(|focus| !focus.is_focused()),
                                        sound,
                                    );
                                    execution_summary = Some(command_block_report_parts(block).0);
                                    summary_pending = true;
                                    let rendered = render_command_block_report(block);
                                    let captured_bytes = rendered.len();
                                    let buffer = crate::clipboard::ClipboardBuffer::new(rendered).with_execution_summary(command_block_report_parts(block).0);
                                    debug_log(
                                        "command_block_dispatch",
                                        &format!(
                                            "lines={} results={} captured_bytes={captured_bytes}",
                                            block.lines.len(),
                                            block.results.len()
                                        ),
                                    );
                                    retain_or_dispatch_capture(
                                        buffer,
                                        focus.as_ref().is_some_and(|focus| focus.may_publish()),
                                        &mut clipboard_dispatch,
                                    )?;
                                    command_block = None;
                                }

                                transcript = Transcript::default();
                                commands.clear();
                                continue;
                            }

                            // A skip-listed command line with no visible output
                            // leaves the clipboard untouched. Any output, such as
                            // an error message, is captured as usual.
                            if skip_listed && transcript_is_visibly_empty(&transcript, rows, cols) {
                                debug_log("capture_skipped", "reason=skip_listed_no_output");
                                transcript = Transcript::default();
                                commands.clear();
                                continue;
                            }

                            let rendered =
                                render_transcript(&transcript, rows, cols, status, &commands);
                            let captured_bytes = rendered.len();
                            let buffer = crate::clipboard::ClipboardBuffer::new(rendered);

                            debug_log(
                                "clipboard_dispatch_begin",
                                &format!(
                                    "capturing_before={capturing_before} capturing_after={} captured_bytes={captured_bytes}",
                                    capture.capturing
                                ),
                            );

                            retain_or_dispatch_capture(
                                buffer,
                                focus.as_ref().is_some_and(|focus| focus.may_publish()),
                                &mut clipboard_dispatch,
                            )?;
                            debug_log(
                                "clipboard_capture_retained",
                                &format!(
                                    "capturing_before={capturing_before} capturing_after={} captured_bytes={captured_bytes}",
                                    capture.capturing
                                ),
                            );

                            transcript = Transcript::default();
                            commands.clear();
                        }
                    }
                }

                stdout
                    .flush()
                    .map_err(|error| format!("CVB: stdout flush failed: {error}"))?;

                if let Some(pager) = chunk_pager.as_ref()
                    && !pager.is_publishing()
                {
                    show_chunk_pager_status(pager, cols)?;
                }
            }
        }
        Ok(())
    })();

    // The pager owns temporary cooked-terminal changes and a status line.
    // Always restore both if the proxy exits while a part is awaiting input.
    if chunk_pager.take().is_some() {
        let _ = crate::clipboard::clear_chunk_status();
        debug_log(
            "clipboard_chunk_pager_interrupted",
            "proxy event loop ended",
        );
    }

    // Socket closure is authoritative for session revocation. Never delay
    // terminal restoration or child reaping to send a best-effort UNREGISTER.
    drop(master_client.take());

    if focus.is_some() {
        let mut out = stdout.lock();
        let _ = out
            .write_all(crate::focus::DISABLE)
            .and_then(|()| out.flush());
    }

    let finalization_result = if let Some(block) = command_block.as_ref() {
        let rendered = render_command_block_report(block);
        let buffer = crate::clipboard::ClipboardBuffer::new(rendered).with_execution_summary(command_block_report_parts(block).0);
        debug_log(
            "command_block_incomplete_dispatch",
            &format!(
                "lines={} consumed={} completed={}",
                block.lines.len(),
                block.consumed,
                block.results.len()
            ),
        );
        if focus.as_ref().is_some_and(|focus| focus.may_publish()) {
            // The proxy event loop has ended, so retain the existing bounded
            // finalization path until shutdown publication is moved onto the
            // same asynchronous drain in a follow-up batch. An automatic
            // capture: the service grants it only against current focus
            // evidence, and it is retained locally otherwise.
            crate::clipboard::process_with_service(
                &buffer,
                crate::clipboard_ipc::PublicationIntent::Automatic,
            )
        } else {
            crate::clipboard::remember(&buffer);
            Ok(())
        }
    } else {
        Ok(())
    };

    match (proxy_result, finalization_result) {
        (Err(proxy_error), Err(finalization_error)) => {
            Err(format!("{proxy_error}; additionally, {finalization_error}"))
        }
        (Err(proxy_error), _) => Err(proxy_error),
        (Ok(()), Err(finalization_error)) => Err(finalization_error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

fn take_repaste_request(command_pending: &mut bool, request_confirmed: &mut bool) -> bool {
    let command = std::mem::take(command_pending);
    let request = std::mem::take(request_confirmed);
    command && request
}

fn handle_control_message(
    message: ControlMessage,
    control: &ControlChannel,
    transcript: &mut Transcript,
    repaste_request_confirmed: &mut bool,
    man_request_confirmed: &mut bool,
    man_request_buffer: &mut Option<crate::clipboard::ClipboardBuffer>,
) -> Result<(), String> {
    match message {
        ControlMessage::Exit => {}

        ControlMessage::RepasteRequest { id } => {
            let (status, message) = if crate::clipboard::last_copy().is_some() {
                *repaste_request_confirmed = true;
                (0, String::new())
            } else {
                (
                    1,
                    "CVB: nothing has been copied yet in this session".to_string(),
                )
            };

            debug_log("repaste_request", &format!("id={id} status={status}"));

            control.send(&ControlMessage::TargetResponse {
                id,
                status,
                message,
            })?;
        }

        ControlMessage::ManualRequest { id } => {
            let (status, message) = match crate::context::get_context_initialization() {
                Ok(text) => {
                    *man_request_buffer =
                        Some(crate::clipboard::ClipboardBuffer::new(text.into_bytes()));
                    *man_request_confirmed = true;
                    (0, String::new())
                }
                Err(error) => (1, error),
            };

            debug_log("manual_request", &format!("id={id} status={status}"));
            control.send(&ControlMessage::TargetResponse {
                id,
                status,
                message,
            })?;
        }

        ControlMessage::TargetRequest { id, cwd, args } => {
            let arg_count = args.len();

            debug_log("target_request", &format!("id={id} arg_count={arg_count}"));

            let paths = args
                .into_iter()
                .map(std::path::PathBuf::from)
                .collect::<Vec<_>>();

            let base_dir = std::path::PathBuf::from(cwd);
            let leaves = crate::build_path_leaves(&paths, &base_dir);
            let status = if leaves.iter().all(|(_, _, succeeded)| *succeeded) {
                0
            } else {
                1
            };

            for (label, contents, _) in leaves {
                transcript.push_literal(label.as_bytes());
                transcript.push_literal(b"\n--------\n");
                transcript.push_literal(&contents);

                if !contents.ends_with(b"\n") {
                    transcript.push_literal(b"\n");
                }
            }

            control.send(&ControlMessage::TargetResponse {
                id,
                status,
                message: String::new(),
            })?;
        }

        ControlMessage::TargetResponse { .. } => {}
    }

    Ok(())
}

fn capture_screen(
    terminal: &mut vt100::Parser,
) -> Result<crate::clipboard::ClipboardBuffer, String> {
    terminal.screen_mut().set_scrollback(usize::MAX);
    terminal.screen_mut().set_scrollback(0);

    let text = screen_viewport_to_text(terminal);
    let processed = if text.is_empty() {
        "The captured terminal screen contains no visible text.".to_string()
    } else {
        text
    };

    Ok(crate::clipboard::ClipboardBuffer::new(
        processed.into_bytes(),
    ))
}

fn screen_viewport_to_text(terminal: &mut vt100::Parser) -> String {
    let (_, cols) = terminal.screen().size();

    terminal.screen_mut().set_scrollback(0);

    terminal
        .screen()
        .rows(0, cols)
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end_matches('\n')
        .to_string()
}

fn screen_to_text(terminal: &mut vt100::Parser) -> String {
    let (_, cols) = terminal.screen().size();

    terminal.screen_mut().set_scrollback(usize::MAX);
    let max_scrollback = terminal.screen().scrollback();

    let mut output = Vec::new();

    for offset in (1..=max_scrollback).rev() {
        terminal.screen_mut().set_scrollback(offset);

        if let Some(row) = terminal.screen().rows(0, cols).next() {
            output.push(row);
        }
    }

    terminal.screen_mut().set_scrollback(0);

    for row in terminal.screen().rows(0, cols) {
        output.push(row);
    }

    output.join("\n").trim_end_matches('\n').to_string()
}

fn make_raw(original: &Termios) -> Termios {
    let mut raw = original.clone();

    termios::cfmakeraw(&mut raw);

    raw
}

fn terminal_size() -> Result<Winsize, String> {
    let stdin = io::stdin();

    let mut winsize = Winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };

    unsafe {
        tiocgwinsz(stdin.as_raw_fd(), &mut winsize)
            .map_err(|error| format!("CVB: unable to determine terminal size: {error}"))?;
    }

    if winsize.ws_row == 0 || winsize.ws_col == 0 {
        return Err("CVB: terminal reported an invalid size".to_string());
    }

    Ok(winsize)
}

fn resize_pty(master: &OwnedFd, child: Pid) -> Result<Winsize, String> {
    let winsize = terminal_size()?;

    unsafe {
        tiocswinsz(master.as_raw_fd(), &winsize)
            .map_err(|error| format!("CVB: unable to resize PTY: {error}"))?;
    }

    signal::kill(child, Signal::SIGWINCH)
        .map_err(|error| format!("CVB: unable to forward SIGWINCH: {error}"))?;

    Ok(winsize)
}

fn status_to_code(status: WaitStatus) -> i32 {
    match status {
        WaitStatus::Exited(_, code) => code,
        WaitStatus::Signaled(_, signal, _) => 128 + signal as i32,
        _ => 1,
    }
}

fn terminate_and_reap_child(child: Pid) -> Result<(), String> {
    match signal::kill(child, Signal::SIGKILL) {
        Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
        Err(error) => {
            return Err(format!(
                "CVB: unable to terminate child after proxy failure: {error}"
            ));
        }
    }

    loop {
        match waitpid(child, None) {
            Ok(_) | Err(nix::errno::Errno::ECHILD) => return Ok(()),
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => {
                return Err(format!(
                    "CVB: unable to reap child after proxy failure: {error}"
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        screen_to_text, screen_viewport_to_text, publish_explicit_capture,
        retain_or_dispatch_capture, take_repaste_request, ClipboardDispatch,
    };

    #[test]
    fn repaste_requires_both_command_marker_and_control_request() {
        let mut command_pending = true;
        let mut request_confirmed = false;
        assert!(!take_repaste_request(
            &mut command_pending,
            &mut request_confirmed
        ));
        assert!(!command_pending);
        assert!(!request_confirmed);

        command_pending = false;
        request_confirmed = true;
        assert!(!take_repaste_request(
            &mut command_pending,
            &mut request_confirmed
        ));

        command_pending = true;
        request_confirmed = true;
        assert!(take_repaste_request(
            &mut command_pending,
            &mut request_confirmed
        ));
        assert!(!command_pending);
        assert!(!request_confirmed);
    }

    #[test]
    fn proxy_failure_cleanup_terminates_and_reaps_child() {
        use nix::errno::Errno;
        use nix::sys::wait::{WaitPidFlag, waitpid};
        use nix::unistd::{ForkResult, fork};

        let child = match unsafe { fork() }.expect("fork") {
            ForkResult::Parent { child } => child,
            ForkResult::Child => loop {
                unsafe {
                    libc::pause();
                }
            },
        };

        super::terminate_and_reap_child(child).expect("cleanup");

        assert!(matches!(
            waitpid(child, Some(WaitPidFlag::WNOHANG)),
            Err(Errno::ECHILD)
        ));
    }

    #[test]
    fn renders_plain_multiline_output() {
        let mut terminal = vt100::Parser::new(24, 80, 64);

        terminal.process(b"ONE\r\nTWO\r\nTHREE\r\n");

        assert_eq!(screen_to_text(&mut terminal), "ONE\nTWO\nTHREE");
    }

    #[test]
    fn strips_ansi_escape_sequences_from_text() {
        let mut terminal = vt100::Parser::new(24, 80, 64);

        terminal.process(b"\x1b[31mRED\x1b[0m\r\n");

        assert_eq!(screen_to_text(&mut terminal), "RED");
    }

    #[test]
    fn renders_carriage_return_rewrites() {
        let mut terminal = vt100::Parser::new(24, 80, 64);

        terminal.process(b"progress 10%\rprogress 100%\r\n");

        assert_eq!(screen_to_text(&mut terminal), "progress 100%");
    }

    #[test]
    fn renders_scrolled_back_output() {
        let mut terminal = vt100::Parser::new(3, 80, 64);

        terminal.process(b"ONE\r\nTWO\r\nTHREE\r\nFOUR\r\nFIVE\r\n");

        assert_eq!(screen_to_text(&mut terminal), "ONE\nTWO\nTHREE\nFOUR\nFIVE");
    }

    #[test]
    fn screenshot_rendering_excludes_scrollback() {
        let mut terminal = vt100::Parser::new(3, 80, 64);

        terminal.process(b"ONE\r\nTWO\r\nTHREE\r\nFOUR\r\nFIVE");

        assert_eq!(screen_viewport_to_text(&mut terminal), "THREE\nFOUR\nFIVE");
    }

    #[test]
    fn terminal_capture_and_transcript_follow_capture_state() {
        let sample_data = b"some command output";

        // Capturing: both capture and transcript record output.
        let mut capture = super::CaptureState::default();
        capture.start();
        let mut transcript = super::Transcript::default();

        super::capture_terminal_output(&mut capture, &mut transcript, sample_data);

        assert_eq!(capture.end().as_slice(), sample_data);
        assert_eq!(
            transcript.segments,
            vec![super::TranscriptSegment::Terminal(sample_data.to_vec())]
        );

        // Not capturing: neither records output.
        let mut capture = super::CaptureState::default();
        let mut transcript = super::Transcript::default();

        super::capture_terminal_output(&mut capture, &mut transcript, sample_data);

        assert!(capture.end().is_empty());
        assert!(transcript.segments.is_empty());
    }

    #[test]
    fn unfocused_output_waits_in_the_queue_and_publishes_when_focus_arrives() {
        // Bytes no other test produces, so a parallel test cannot fake a
        // pass or a failure through the shared saved buffer.
        let output = format!(
            "unfocused-output-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        )
        .into_bytes();
        let buffer = crate::clipboard::ClipboardBuffer::new(output.clone());
        let mut dispatch = ClipboardDispatch::default();

        retain_or_dispatch_capture(buffer, false, &mut dispatch).unwrap();

        // Retained in the publication queue, remembered for repaste, and
        // published once confirmed focus arrives.
        assert_eq!(
            crate::clipboard::last_copy().map(|last| last.as_bytes().to_vec()),
            Some(output.clone())
        );
        assert!(dispatch.has_pending());
        assert!(dispatch.begin(false, true).is_none());
        assert_eq!(
            dispatch.begin(true, true),
            Some((output, crate::clipboard_ipc::PublicationIntent::Automatic))
        );
    }

    #[test]
    fn focused_output_is_queued_for_publication() {
        let output = format!(
            "focused-output-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        )
        .into_bytes();
        let buffer = crate::clipboard::ClipboardBuffer::new(output.clone());
        let mut dispatch = ClipboardDispatch::default();

        retain_or_dispatch_capture(buffer, true, &mut dispatch).unwrap();

        assert_eq!(
            dispatch.begin(true, true).map(|(bytes, _)| bytes),
            Some(output)
        );
    }

    #[test]
    fn deliberate_publications_are_queued_with_explicit_intent() {
        let requested = format!(
            "repaste-target-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        )
        .into_bytes();
        let buffer = crate::clipboard::ClipboardBuffer::new(requested.clone());
        let mut dispatch = ClipboardDispatch::default();

        publish_explicit_capture(buffer, &mut dispatch).unwrap();

        // A deliberate action publishes without focus evidence and stays
        // available for repaste.
        assert_eq!(
            crate::clipboard::last_copy().map(|last| last.as_bytes().to_vec()),
            Some(requested.clone())
        );
        assert_eq!(
            dispatch.begin(false, true),
            Some((requested, crate::clipboard_ipc::PublicationIntent::Explicit))
        );
    }
}
