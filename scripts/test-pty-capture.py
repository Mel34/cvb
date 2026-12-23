#!/usr/bin/env python3
"""Exercise CVB's real interactive PTY, marker, transcript, and clipboard path."""

import fcntl
import hashlib
import os
import pty
import select
import signal
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from test_support.fake_clipboard_service import (
    FakeClipboardService,
    clipboard_files,
    publish_clipboard,
)

ROOT = Path(__file__).resolve().parents[1]
START = b"\x1b]777;CVB;START\x07"
END_PREFIX = b"\x1b]777;CVB;END;"

passed = 0
failed = 0
buffer = bytearray()
master = None
child_pid = None


def check(name, condition, detail=""):
    global passed, failed
    if condition:
        passed += 1
        print(f"ok   {name}", flush=True)
    else:
        failed += 1
        print(f"FAIL {name}", flush=True)
        if detail:
            if isinstance(detail, bytes):
                print(
                    f"     payload length={len(detail)} bytes; "
                    f"detail={detail!r}",
                    flush=True,
                )
            else:
                print(f"     {str(detail)[:300]!r}", flush=True)


def read_until(marker, timeout=10):
    deadline = time.monotonic() + timeout
    while True:
        position = buffer.find(marker)
        if position >= 0:
            result = bytes(buffer[:position])
            del buffer[:position + len(marker)]
            return result

        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(f"timed out waiting for {marker!r}")

        ready, _, _ = select.select([master], [], [], min(remaining, 0.2))
        if not ready:
            continue

        try:
            data = os.read(master, 65536)
        except OSError as error:
            raise RuntimeError(f"PTY closed: {error}") from error

        if not data:
            raise RuntimeError("PTY closed before expected marker")
        buffer.extend(data)


def read_until_end_marker(timeout=10):
    deadline = time.monotonic() + timeout
    while True:
        position = buffer.find(END_PREFIX)
        if position >= 0:
            marker_end = position + len(END_PREFIX) + 4
            if len(buffer) >= marker_end:
                status = buffer[position + len(END_PREFIX):marker_end - 1]
                if status.isdigit() and buffer[marker_end - 1] == 0x07:
                    result = bytes(buffer[:position])
                    del buffer[:marker_end]
                    return result

        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("timed out waiting for CVB command completion")

        ready, _, _ = select.select([master], [], [], min(remaining, 0.2))
        if not ready:
            continue

        try:
            data = os.read(master, 65536)
        except OSError as error:
            raise RuntimeError(f"PTY closed: {error}") from error

        if not data:
            raise RuntimeError("PTY closed before command completion")
        buffer.extend(data)


def resize_terminal(rows, cols):
    fcntl.ioctl(master, 0x5414, struct.pack("HHHH", rows, cols, 0, 0))


def wait_for_payload(directory, count, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        files = clipboard_files(directory)
        if len(files) >= count:
            return [path.read_bytes() for path in files]

        ready, _, _ = select.select([master], [], [], 0.1)
        if ready:
            try:
                data = os.read(master, 65536)
                if data:
                    buffer.extend(data)
            except OSError:
                pass

        result = os.waitid(
            os.P_PID,
            child_pid,
            os.WEXITED | os.WNOHANG | os.WNOWAIT,
        )
        if result is not None and result.si_pid:
            files = clipboard_files(directory)
            if len(files) >= count:
                return [path.read_bytes() for path in files]

            raise RuntimeError(
                "CVB exited before clipboard capture; terminal output: "
                + bytes(buffer).decode("utf-8", "replace")
            )

    raise TimeoutError(f"timed out waiting for clipboard payload {count}")


def run_command(
    name,
    command,
    clipboard_dir,
    expected,
    forbidden=(),
    focus_after=False,
    terminal_expected=(),
):
    before = len(clipboard_files(clipboard_dir))
    os.write(master, command.encode("utf-8") + b"\n")
    # Wait for the shell command to finish before waiting for clipboard
    # publication. These commands run while the terminal is focused; output
    # completing unfocused is never published (see the deferred-output test).
    terminal_output = read_until_end_marker()
    if terminal_expected:
        # CVB may answer output seen in the same read as the END marker
        # (re-enabling focus reports, for example) just after END.
        drain_terminal(0.2)
        terminal_output += bytes(buffer)
    if focus_after:
        os.write(master, b"\x1b[I")
    payloads = wait_for_payload(clipboard_dir, before + 1)
    payload = payloads[before]

    check(
        name,
        all(item in payload for item in expected)
        and all(item not in payload for item in forbidden)
        and all(item in terminal_output for item in terminal_expected),
        (payload, terminal_output),
    )
    return payload


def drain_terminal(quiet=0.15):
    """Consume terminal output until the PTY has been quiet for `quiet` seconds."""
    while True:
        ready, _, _ = select.select([master], [], [], quiet)
        if not ready:
            return
        try:
            data = os.read(master, 65536)
        except OSError:
            return
        if not data:
            return
        buffer.extend(data)


def run_skipped(name, command, clipboard_dir, settle=0.5):
    """Run a command that must leave the clipboard untouched.

    Waiting for the END marker proves the command line has finished, so a
    typed-ahead line can never be echoed inside this command's capture
    window. The settle delay then gives any wrongly dispatched capture time
    to land before the capture count is compared.
    """
    drain_terminal()
    buffer.clear()
    before = len(clipboard_files(clipboard_dir))
    os.write(master, command.encode("utf-8") + b"\n")
    read_until_end_marker()
    time.sleep(settle)
    after = len(clipboard_files(clipboard_dir))
    check(name, after == before, f"{after - before} new capture(s)")


def main():
    global master, child_pid

    build = subprocess.run(
        ["cargo", "build", "--bin", "cvb"],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    if build.returncode:
        print(build.stdout, file=sys.stderr)
        print(build.stderr, file=sys.stderr)
        return 1

    binary = ROOT / "target" / "debug" / "cvb"

    with tempfile.TemporaryDirectory(prefix="cvb-pty-test-") as temporary:
        work = Path(temporary)
        home = work / "home"
        config = work / "config"
        runtime = work / "runtime"
        fake_bin = work / "bin"
        clipboard_dir = work / "clipboard"

        for directory in (home, config, runtime, fake_bin, clipboard_dir):
            directory.mkdir(parents=True)

        (home / ".bashrc").write_text("")
        cvb_config = config / "cvb"
        cvb_config.mkdir(parents=True, exist_ok=True)
        (cvb_config / "limit").write_text("400000\n")
        init_file = work / "parent-init"
        history_file = work / "history"
        parent_history_file = work / "parent-history"
        for path in (init_file, history_file, parent_history_file):
            path.write_text("")

        # The session shell has no `cvb` of its own: the real function comes
        # from data/cvb.bash in the user's parent shell, which this harness
        # does not source. A shim on PATH stands in for the installed binary.
        cvb_shim = fake_bin / "cvb"
        cvb_shim.write_text(f"#!/bin/sh\nexec {binary} \"$@\"\n")
        cvb_shim.chmod(0o755)

        control_source = ROOT / "data" / "cvb.bash"
        env = os.environ.copy()
        env.update({
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(config),
            "XDG_RUNTIME_DIR": str(runtime),
            "CVB_INIT_FILE": str(init_file),
            "CVB_HISTORY_FILE": str(history_file),
            "CVB_PARENT_HISTORY_FILE": str(parent_history_file),
            # Normally exported by the parent shell's cvb function; set here so
            # the harness does not depend on being run inside a CVB session.
            "CVB_CWD_FILE": str(work / "cwd"),
            "CVB_BASH_SOURCE": str(control_source),
            "CVB_BASH_SHA256": hashlib.sha256(
                control_source.read_bytes()
            ).hexdigest(),
            "CVB_CONTROL_BASH_SOURCE": str(ROOT / "data" / "cvb-control.bash"),
            "TERM": "xterm",
            "HISTFILE": str(home / ".bash_history"),
            "PATH": str(fake_bin) + os.pathsep + env.get("PATH", ""),
        })

        service = FakeClipboardService(runtime, clipboard_dir)

        pid, master_fd = pty.fork()
        if pid == 0:
            os.execve(str(binary), [str(binary)], env)

        child_pid = pid
        master = master_fd
        fcntl.ioctl(master, 0x5414, struct.pack("HHHH", 24, 80, 0, 0))

        try:
            read_until_end_marker()
            check("interactive CVB session starts", True)

            # Focus selection (src/focus.rs): a session never assumes focus
            # at startup, so the session-start capture is not published; it
            # is retained in the session for explicit repaste.
            launch_captures = clipboard_files(clipboard_dir)
            check(
                "session start publishes nothing without confirmed focus",
                not launch_captures,
                [path.name for path in launch_captures],
            )

            focus_file = runtime / "cvb" / "focus" / str(child_pid)

            def focus_state():
                fields = focus_file.read_text().split()
                return int(fields[1]), int(fields[2])

            def wait_for_focus(expected):
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline:
                    try:
                        state = focus_state()
                    except (OSError, ValueError, IndexError):
                        state = None
                    if state is not None and state[0] == expected:
                        return state
                    time.sleep(0.05)
                return None

            # The harness acts as the terminal: report the window as
            # focused, the way a real terminal does once its window is
            # mapped. Input written before the proxy enters raw mode is
            # flushed by its own TCSAFLUSH, so the report is sent only now.
            os.write(master, b"\x1b[I")
            started = wait_for_focus(1)
            check(
                "a focus-in report establishes the session's focus state",
                started is not None,
                started,
            )

            run_command(
                "captures ordinary command output",
                "printf 'PTY_SINGLE_OK\\n'",
                clipboard_dir,
                (b"Terminal output:", b"PTY_SINGLE_OK"),
            )

            os.write(master, b"\x1b[O")
            lost = wait_for_focus(0)
            check("a focus-out report is published", lost is not None, lost)

            os.write(master, b"\x1b[I")
            gained = wait_for_focus(1)
            check(
                "a focus-in report is published with a later time",
                gained is not None and started is not None and gained[1] > started[1],
                (started, gained),
            )

            # Simulate a second live CVB proxy whose focus-out report arrives
            # after this terminal's focus-in and completed command. In the
            # contested interval, no automatic copy is allowed. Once the peer
            # clears its focus record, the waiting proxy must publish without
            # further keyboard input, PTY output or service traffic.
            peer = os.getpid()
            peer_path = focus_file.parent / str(peer)
            peer_start = Path(f"/proc/{peer}/stat").read_text().rsplit(")", 1)[1].split()[19]

            def publish_peer(focused):
                path = peer_path.with_suffix(".tmp")
                path.write_text(f"{peer} {focused} {time.monotonic_ns()} {peer_start}\n")
                path.replace(peer_path)

            os.write(master, b"\x1b[O")
            if wait_for_focus(0) is None:
                raise RuntimeError("peer-focus test focus-out failed")
            publish_peer(1)
            contested_before = len(clipboard_files(clipboard_dir))
            os.write(master, b"printf 'PEER_FOCUS_RELEASE_MARKER\\n'\n")
            read_until_end_marker()
            drain_terminal(0.35)
            os.write(master, b"\x1b[I")
            if wait_for_focus(1) is None:
                raise RuntimeError("peer-focus test focus-in failed")
            drain_terminal(0.35)
            check("contested focus does not publish", len(clipboard_files(clipboard_dir)) == contested_before)
            publish_peer(0)
            try:
                payloads = wait_for_payload(clipboard_dir, contested_before + 1, timeout=4)
                check("peer focus-out wakes deferred publication", b"PEER_FOCUS_RELEASE_MARKER" in payloads[contested_before])
            except TimeoutError as error:
                check("peer focus-out wakes deferred publication", False, str(error))
                # Keep the remaining harness meaningful on the old revision.
                os.write(master, b"\x1b[O\x1b[I")
                wait_for_payload(clipboard_dir, contested_before + 1)
            finally:
                peer_path.unlink(missing_ok=True)

            # The semi-automatic policy: output completing while the terminal
            # is unfocused stays pending and is published automatically when
            # confirmed focus returns, with fresh authorization for the new
            # attempt. The published report is then suppressed when pasted
            # back, restoring the displaced command for a second explicit
            # paste by the user.
            os.write(master, b"\x1b[O")
            if wait_for_focus(0) is None:
                raise RuntimeError("deferred-output test focus-out failed")
            os.write(master, b"printf 'DEFERRED_REPORT_MARKER\\n'\n")
            read_until_end_marker()
            displaced = b"printf 'RECOVERED_COMMAND_OK\\n'\n"
            publish_clipboard(clipboard_dir, displaced)
            report_before = len(clipboard_files(clipboard_dir))
            os.write(master, b"\x1b[I")
            if wait_for_focus(1) is None:
                raise RuntimeError("deferred-output test focus-in failed")
            report_payloads = wait_for_payload(clipboard_dir, report_before + 1)
            report = report_payloads[report_before]
            check(
                "deferred output is published when focus returns",
                b"DEFERRED_REPORT_MARKER" in report,
                report,
            )
            wrapped_report = b"\x1b[200~" + report + b"\x1b[201~"
            restore_before = len(clipboard_files(clipboard_dir))
            os.write(master, wrapped_report)
            restored_payloads = wait_for_payload(clipboard_dir, restore_before + 1)
            check(
                "deferred report paste restores displaced command without executing report",
                restored_payloads[-1] == displaced
                and b"DEFERRED_REPORT_MARKER" not in bytes(buffer),
                restored_payloads[-1],
            )
            repeated_before = len(clipboard_files(clipboard_dir))
            os.write(master, wrapped_report)
            time.sleep(0.25)
            check(
                "repeated report paste is suppressed without replaying recovery",
                len(clipboard_files(clipboard_dir)) == repeated_before,
                clipboard_files(clipboard_dir),
            )
            execution_before = len(clipboard_files(clipboard_dir))
            os.write(master, b"\x1b[200~" + restored_payloads[-1] + b"\x1b[201~")
            execution_payloads = wait_for_payload(clipboard_dir, execution_before + 1)
            check(
                "restored command block executes exactly once after explicit paste",
                execution_payloads[-1].splitlines().count(b"RECOVERED_COMMAND_OK") == 1
                and b"Command block: 1 passed, 0 failed, 0 incomplete." in execution_payloads[-1],
                execution_payloads[-1],
            )

            # An external clipboard owner must win over a stale CVB report.
            # Suppressing our own report is still correct; publishing a
            # recovery over the new owner's selection is not.
            newer_owner = b"printf 'EXTERNAL_CLIPBOARD_OWNER\\n'\n"
            publish_clipboard(clipboard_dir, newer_owner)
            takeover_count = len(clipboard_files(clipboard_dir))
            os.write(
                master,
                b"\x1b[200~" + execution_payloads[-1] + b"\x1b[201~",
            )
            time.sleep(0.3)
            current_files = clipboard_files(clipboard_dir)
            check(
                "stale report paste does not replace newer external clipboard ownership",
                len(current_files) == takeover_count
                and current_files[-1].read_bytes() == newer_owner,
                current_files[-1].read_bytes(),
            )

            # Terminals rewrite pasted text: rediwm-terminal (libvterm) and
            # xterm turn LF into CR. CVB's own report must still be recognized.
            external = b"PTY_EXTERNAL_BEFORE_CR_PASTE\n"
            publish_clipboard(clipboard_dir, external)
            report_before = len(clipboard_files(clipboard_dir))
            os.write(master, b"printf 'PTY_CR_REPORT\\n'\n")
            read_until_end_marker()
            cr_report = wait_for_payload(clipboard_dir, report_before + 1)[report_before]
            drain_terminal()
            buffer.clear()
            restore_before = len(clipboard_files(clipboard_dir))
            os.write(master, b"\x1b[200~" + cr_report.replace(b"\n", b"\r") + b"\x1b[201~")
            try:
                restored = wait_for_payload(clipboard_dir, restore_before + 1, timeout=5)[-1]
            except TimeoutError:
                restored = None
            drain_terminal(0.5)
            check(
                "own report pasted with CR line endings is suppressed and restores the clipboard",
                restored == external
                and b"command not found" not in bytes(buffer)
                and b"Command block results" not in bytes(buffer),
                (restored, bytes(buffer)[-300:]),
            )

            # A report may outlive CVB's two remembered clipboard snapshots,
            # and chat/terminal copy may add prompt text or Markdown escapes.
            # Neither form may reach Bash, even without an exact match.
            altered_reports = [
                b"Command block results:\r\r"
                b"Command 1/2: git push origin --delete old\r"
                b"Terminal output:\r  - [deleted] old\r"
                b"Exit status: 0 (PASS)\r",
                (
                    "● ~/Projects/rediwm ▶ Command block results:\\\n"
                    "Command 1/2: git fetch origin\n"
                    "Exit status: 0 (PASS)\n"
                ).encode(),
            ]
            for report_index, altered_report in enumerate(altered_reports, 1):
                buffer.clear()
                writes_before = len(clipboard_files(clipboard_dir))
                os.write(
                    master,
                    b"\x1b[200~" + altered_report + b"\x1b[201~",
                )
                drain_terminal(0.5)
                check(
                    f"reformatted or stale report {report_index} never executes",
                    len(clipboard_files(clipboard_dir)) == writes_before
                    and b"command not found" not in bytes(buffer)
                    and b"Command block results" not in bytes(buffer),
                    bytes(buffer)[-300:],
                )

            # Focus reports typed inside a command line are stripped before
            # the shell sees them. The trailing focus-out leaves the session
            # unfocused, so the capture publishes when focus returns.
            run_command(
                "focus reports typed into a command never reach the shell",
                "printf 'PTY_FOCUS_%s\\n' \x1b[Oab\x1b[Ic\x1b[O",
                clipboard_dir,
                (b"PTY_FOCUS_abc",),
                focus_after=True,
            )

            # A program that turns focus reports off does not silence the
            # session: the proxy switches them back on. The mode change
            # invalidated the focus evidence, so the capture stays pending
            # until a fresh focus report arrives.
            del buffer[:]
            mode_before = len(clipboard_files(clipboard_dir))
            os.write(master, b"printf '\\033[?1004l'\n")
            mode_output = read_until_end_marker()
            drain_terminal(0.3)
            check(
                "a program that turns focus reports off does not silence the session",
                b"\x1b[?1004h" in mode_output + bytes(buffer)
                and len(clipboard_files(clipboard_dir)) == mode_before,
                bytes(buffer)[-200:],
            )

            # A fresh focus report publishes the retained capture and
            # resumes automatic publication.
            os.write(master, b"\x1b[I")
            pending_payloads = wait_for_payload(clipboard_dir, mode_before + 1)
            check(
                "a fresh focus report publishes output retained across a mode change",
                b"completed successfully" in pending_payloads[mode_before],
                pending_payloads[mode_before],
            )

            run_command(
                "captures multiline conditional",
                """if true; then
    printf 'PTY_IF_OK\\n'
else
    printf 'PTY_WRONG_BRANCH\\n'
fi""",
                clipboard_dir,
                (b"PTY_IF_OK",),
                (b"PTY_WRONG_BRANCH",),
            )

            run_command(
                "captures stderr written to terminal",
                "printf 'PTY_STDERR_OK\\n' >&2",
                clipboard_dir,
                (b"PTY_STDERR_OK",),
            )

            # ANSI formatting should preserve visible text without leaking escapes.
            run_command(
                "handles ANSI color control sequences",
                "printf 'PTY_ANSI_BEGIN\\n'; "
                "printf '\\033[31mPTY_ANSI_TEXT\\033[0m\\n'; "
                "printf 'PTY_ANSI_END\\n'",
                clipboard_dir,
                (b"PTY_ANSI_BEGIN", b"PTY_ANSI_TEXT", b"PTY_ANSI_END"),
                (b"\x1b",),
            )

            # Carriage return should replace the existing line contents.
            run_command(
                "handles carriage-return line rewrites",
                "printf 'PTY_CR_BEGIN\\n'; "
                "printf 'PTY_CR_OLD\\rPTY_CR_NEW\\n'; "
                "printf 'PTY_CR_END\\n'",
                clipboard_dir,
                (b"PTY_CR_BEGIN", b"PTY_CR_NEW", b"PTY_CR_END"),
                (b"PTY_CR_OLD",),
            )

            # Backspace moves left; subsequent characters overwrite existing text.
            run_command(
                "handles backspace cursor movement",
                "printf 'PTY_BS_BEGIN\\n'; "
                "printf 'ABCDE\\b\\bXY\\n'; "
                "printf 'PTY_BS_END\\n'",
                clipboard_dir,
                (b"PTY_BS_BEGIN", b"ABCXY", b"PTY_BS_END"),
                (b"ABCDE",),
            )

            # Horizontal tabs should expand to terminal tab stops.
            run_command(
                "handles horizontal tab expansion",
                "printf 'PTY_TAB_BEGIN\\n'; "
                "printf 'A\\tB\\n'; "
                "printf 'PTY_TAB_END\\n'",
                clipboard_dir,
                (b"PTY_TAB_BEGIN", b"A       B", b"PTY_TAB_END"),
                (b"A\tB",),
            )

            # Cursor-up and erase-line sequences should capture the final visible text.
            run_command(
                "handles ANSI cursor movement and line erasure",
                "printf 'PTY_CURSOR_BEGIN\\nPTY_CURSOR_OLD\\n'; "
                "printf '\\033[1A\\033[2KPTY_CURSOR_NEW\\nPTY_CURSOR_END\\n'",
                clipboard_dir,
                (
                    b"PTY_CURSOR_BEGIN",
                    b"PTY_CURSOR_NEW",
                    b"PTY_CURSOR_END",
                ),
                (b"PTY_CURSOR_OLD",),
            )

            # UTF-8 output should survive capture without character corruption.
            run_command(
                "preserves UTF-8 terminal output",
                "printf 'PTY_UTF8_BEGIN\\n'; "
                "printf 'Zażółć 世界\\n'; "
                "printf 'PTY_UTF8_END\\n'",
                clipboard_dir,
                (
                    b"PTY_UTF8_BEGIN",
                    "Zażółć 世界".encode("utf-8"),
                    b"PTY_UTF8_END",
                ),
                (b"\xef\xbf\xbd",),
            )

            # Wide Unicode characters occupy two terminal cells.
            run_command(
                "handles wide Unicode terminal characters",
                "printf 'PTY_WIDE_BEGIN\\n'; "
                "printf '界X\\n'; "
                "printf 'PTY_WIDE_END\\n'",
                clipboard_dir,
                (
                    b"PTY_WIDE_BEGIN",
                    "界X".encode("utf-8"),
                    b"PTY_WIDE_END",
                ),
                (b"\xef\xbf\xbd",),
            )

            # Combining marks have zero width and must stay attached to the base character.
            run_command(
                "preserves combining Unicode characters",
                "printf 'PTY_COMBINING_BEGIN\\n'; "
                "printf 'éX\\n'; "
                "printf 'PTY_COMBINING_END\\n'",
                clipboard_dir,
                (
                    b"PTY_COMBINING_BEGIN",
                    "e\u0301X".encode("utf-8"),
                    b"PTY_COMBINING_END",
                ),
                (b"\xef\xbf\xbd",),
            )

            # Text beyond the right margin should wrap to the next terminal row.
            run_command(
                "handles automatic right-margin wrapping",
                "printf 'PTY_WRAP_BEGIN\\n'; "
                "printf '%080d' 0; "
                "printf 'X\\nPTY_WRAP_END\\n'",
                clipboard_dir,
                (
                    b"PTY_WRAP_BEGIN",
                    b"0" * 80 + b"\nX",
                    b"PTY_WRAP_END",
                ),
                (b"\xef\xbf\xbd",),
            )

            # Wrapped lines should survive scrollback reconstruction in order.
            scroll_payload = run_command(
                "captures wrapped output across scrollback",
                "printf 'PTY_SCROLL_BEGIN\\n'; "
                "for i in $(seq 1 30); do "
                "printf 'PTY_SCROLL_%02d:' \"$i\"; "
                "printf '%070d' \"$i\"; "
                "printf '\\n'; "
                "done; "
                "printf 'PTY_SCROLL_END\\n'",
                clipboard_dir,
                (
                    b"PTY_SCROLL_BEGIN",
                    b"PTY_SCROLL_01:",
                    b"PTY_SCROLL_15:",
                    b"PTY_SCROLL_30:",
                    b"PTY_SCROLL_END",
                ),
                (b"\xef\xbf\xbd",),
            )
            scroll_markers = (
                b"PTY_SCROLL_BEGIN",
                b"PTY_SCROLL_01:",
                b"PTY_SCROLL_15:",
                b"PTY_SCROLL_30:",
                b"PTY_SCROLL_END",
            )
            check(
                "preserves wrapped scrollback marker order",
                [scroll_payload.find(marker) for marker in scroll_markers]
                == sorted(
                    scroll_payload.find(marker) for marker in scroll_markers
                )
                and all(marker in scroll_payload for marker in scroll_markers),
                scroll_payload,
            )

            # Output without a final newline must still be captured.
            run_command(
                "captures output without a trailing newline",
                "printf 'PTY_PARTIAL_BEGIN'; "
                "printf 'PTY_PARTIAL_BODY'; "
                "printf 'PTY_PARTIAL_END'",
                clipboard_dir,
                (
                    b"PTY_PARTIAL_BEGIN",
                    b"PTY_PARTIAL_BODY",
                    b"PTY_PARTIAL_END",
                ),
                (b"\xef\xbf\xbd",),
            )

            # Empty lines between output must remain present.
            run_command(
                "preserves intentional blank lines",
                "printf 'PTY_BLANK_BEGIN\\n\\n"
                "PTY_BLANK_MIDDLE\\n\\nPTY_BLANK_END\\n'",
                clipboard_dir,
                (
                    b"PTY_BLANK_BEGIN\n\nPTY_BLANK_MIDDLE",
                    b"PTY_BLANK_MIDDLE\n\nPTY_BLANK_END",
                ),
                (b"\xef\xbf\xbd",),
            )

            # CSI insert-character should shift existing characters right.
            run_command(
                "handles ANSI character insertion",
                "printf 'PTY_INSERT_BEGINABCDE\\033[2D\\033[2@\\n"
                "PTY_INSERT_END\\n'",
                clipboard_dir,
                (
                    b"PTY_INSERT_BEGINABC  DE",
                    b"PTY_INSERT_END",
                ),
                (b"\xef\xbf\xbd",),
            )

            # CSI delete-character should shift remaining characters left.
            run_command(
                "handles ANSI character deletion",
                "printf 'PTY_DELETE_BEGINABCDE\\033[3D\\033[2P\\n"
                "PTY_DELETE_END\\n'",
                clipboard_dir,
                (
                    b"PTY_DELETE_BEGINABE",
                    b"PTY_DELETE_END",
                ),
                (b"\xef\xbf\xbd",),
            )

            # CSI 0 K should erase text from the cursor to the line end.
            run_command(
                "handles erase-to-end-of-line",
                "printf 'PTY_ERASE_BEGINDELETE_THIS\\033[11D"
                "\\033[0KPTY_ERASE_END\\n'",
                clipboard_dir,
                (b"PTY_ERASE_BEGINPTY_ERASE_END",),
                (b"DELETE_THIS", b"\xef\xbf\xbd"),
            )

            # OSC terminal-title sequences must not leak into captured text.
            run_command(
                "strips OSC terminal-title sequences",
                "printf 'PTY_OSC_BEGIN\\033]0;"
                "PTY_OSC_TITLE_SHOULD_NOT_LEAK\\007"
                "PTY_OSC_END\\n'",
                clipboard_dir,
                (b"PTY_OSC_BEGIN", b"PTY_OSC_END"),
                (
                    b"PTY_OSC_TITLE_SHOULD_NOT_LEAK",
                    b"\x1b",
                    b"\xef\xbf\xbd",
                ),
            )

            # Clearing the display must remove old text from the rendered screen.
            run_command(
                "handles full-screen erase",
                "printf 'PTY_CLEAR_OLD_BEGIN\\nPTY_CLEAR_OLD_LINE\\n'; "
                "printf '\\033[H\\033[2J'; "
                "printf 'PTY_CLEAR_NEW_SCREEN\\n'",
                clipboard_dir,
                (b"PTY_CLEAR_NEW_SCREEN",),
                (b"PTY_CLEAR_OLD_BEGIN", b"PTY_CLEAR_OLD_LINE"),
            )

            # CSI 2K should remove the selected line without losing its neighbors.
            run_command(
                "erases a line without retaining erased text",
                "printf '\\033[2J\\033[H'; "
                "printf 'PTY_DLINE_BEGIN\\nPTY_DLINE_REMOVE\\n"
                "PTY_DLINE_END\\n'; "
                "printf '\\033[2A\\033[2K'",
                clipboard_dir,
                (b"PTY_DLINE_BEGIN", b"PTY_DLINE_END"),
                (b"PTY_DLINE_REMOVE",),
            )

            # CSI L inserts a blank row and shifts the following rows down.
            run_command(
                "handles ANSI line insertion",
                "printf '\\033[2J\\033[H'; "
                "printf 'PTY_IL_TOP\\nPTY_IL_MIDDLE\\nPTY_IL_BOTTOM'; "
                "printf '\\033[2;1H\\033[1L'; "
                "printf '\\033[5;1HPTY_IL_END\\n'",
                clipboard_dir,
                (
                    b"PTY_IL_TOP\n\nPTY_IL_MIDDLE\n"
                    b"PTY_IL_BOTTOM\nPTY_IL_END",
                ),
                (b"\xef\xbf\xbd",),
            )

            # Scrolling inside a restricted region must not move the rows outside it.
            run_command(
                "respects ANSI scrolling-region boundaries",
                "printf '\\033[2J\\033[HPTY_REGION_TOP\\n"
                "PTY_REGION_ONE\\nPTY_REGION_TWO\\nPTY_REGION_BOTTOM'; "
                "printf '\\033[2;3r\\033[3;1H\\n\\033[r'",
                clipboard_dir,
                (
                    b"PTY_REGION_TOP",
                    b"PTY_REGION_TWO",
                    b"PTY_REGION_BOTTOM",
                ),
                (b"PTY_REGION_ONE",),
            )

            # A CSI sequence split across writes must still be parsed as one sequence.
            run_command(
                "handles CSI sequences split across writes",
                "printf 'PTY_SPLIT_CSI_BEGIN\\n'; "
                "printf '\\033'; sleep 0.05; "
                "printf '[31mPTY_SPLIT_CSI_TEXT\\033'; sleep 0.05; "
                "printf '[0m\\nPTY_SPLIT_CSI_END\\n'",
                clipboard_dir,
                (
                    b"PTY_SPLIT_CSI_BEGIN",
                    b"PTY_SPLIT_CSI_TEXT",
                    b"PTY_SPLIT_CSI_END",
                ),
                (b"\x1b", b"\xef\xbf\xbd"),
            )

            # An OSC sequence split across writes must neither leak nor corrupt text.
            run_command(
                "handles OSC sequences split across writes",
                "printf 'PTY_SPLIT_OSC_BEGIN\\n'; "
                "printf '\\033]0;PTY_SPLIT_OSC_TITLE'; sleep 0.05; "
                "printf '\\007'; "
                "printf 'PTY_SPLIT_OSC_END\\n'",
                clipboard_dir,
                (b"PTY_SPLIT_OSC_BEGIN", b"PTY_SPLIT_OSC_END"),
                (
                    b"PTY_SPLIT_OSC_TITLE",
                    b"\x1b",
                    b"\xef\xbf\xbd",
                ),
            )

            # The renderer must use the terminal width after a resize.
            resize_terminal(24, 40)
            time.sleep(0.1)
            try:
                run_command(
                    "renders output at the resized terminal width",
                    "sleep 0.1; "
                    "printf '\\033[2J\\033[HPTY_RESIZE_BEFORE_BEGIN\\n'; "
                    "printf '%050d' 0; "
                    "printf '\\nPTY_RESIZE_BEFORE_END\\n'",
                    clipboard_dir,
                    (
                        b"PTY_RESIZE_BEFORE_BEGIN",
                        b"0" * 40 + b"\n" + b"0" * 10,
                        b"PTY_RESIZE_BEFORE_END",
                    ),
                    (b"\xef\xbf\xbd",),
                )
            finally:
                resize_terminal(24, 80)
                time.sleep(0.1)

            # Resizing while a command is running must also update transcript rendering.
            resize_before = len(clipboard_files(clipboard_dir))
            buffer.clear()
            os.write(
                master,
                b"printf 'PTY_RESIZE_MID_PHASE\\n'; "
                b"sleep 0.4; "
                b"printf '%050d' 0; "
                b"printf '\\nPTY_RESIZE_MID_END\\n'\n",
            )
            try:
                read_until(START)
                read_until(b"PTY_RESIZE_MID_PHASE")
                resize_terminal(24, 40)
                resize_payloads = wait_for_payload(
                    clipboard_dir, resize_before + 1, timeout=10
                )
                resize_payload = resize_payloads[resize_before]
                check(
                    "tracks terminal resizing during active capture",
                    b"PTY_RESIZE_MID_PHASE" in resize_payload
                    and b"0" * 40 + b"\n" + b"0" * 10 in resize_payload
                    and b"PTY_RESIZE_MID_END" in resize_payload
                    and b"\xef\xbf\xbd" not in resize_payload,
                    resize_payload,
                )
            finally:
                resize_terminal(24, 80)
                time.sleep(0.1)

            # Output sent to the alternate screen must not contaminate the main screen.
            run_command(
                "isolates alternate-screen contents",
                "printf 'PTY_ALT_MAIN_BEGIN\\n'; "
                "printf '\\033[?1049hPTY_ALT_SCREEN_SHOULD_NOT_LEAK'; "
                "sleep 0.05; "
                "printf '\\033[?1049l'; "
                "printf 'PTY_ALT_MAIN_END\\n'",
                clipboard_dir,
                (b"PTY_ALT_MAIN_BEGIN", b"PTY_ALT_MAIN_END"),
                (b"PTY_ALT_SCREEN_SHOULD_NOT_LEAK", b"\xef\xbf\xbd"),
            )

            # Variation selectors should remain attached to their base character.
            run_command(
                "preserves emoji variation selectors",
                "printf 'PTY_VS16_BEGIN\\n❤️\\nPTY_VS16_END\\n'",
                clipboard_dir,
                (
                    b"PTY_VS16_BEGIN",
                    "❤️".encode("utf-8"),
                    b"PTY_VS16_END",
                ),
                (b"\xef\xbf\xbd",),
            )

            # Supplementary-plane UTF-8 must survive terminal rendering unchanged.
            run_command(
                "preserves supplementary-plane Unicode",
                "printf 'PTY_SUPPLEMENTARY_BEGIN\\n𐍈\\n"
                "PTY_SUPPLEMENTARY_END\\n'",
                clipboard_dir,
                (
                    b"PTY_SUPPLEMENTARY_BEGIN",
                    "𐍈".encode("utf-8"),
                    b"PTY_SUPPLEMENTARY_END",
                ),
                (b"\xef\xbf\xbd",),
            )

            # A double-width glyph at the right edge must wrap as a whole glyph.
            run_command(
                "wraps wide Unicode at the right margin",
                "printf '\\033[2J\\033[H'; "
                "printf '%079d' 0 | tr '0' 'A'; "
                "printf '界X\\nPTY_WIDE_MARGIN_END\\n'",
                clipboard_dir,
                (
                    b"A" * 79 + b"\n" + "界X".encode("utf-8"),
                    b"PTY_WIDE_MARGIN_END",
                ),
                (b"\xef\xbf\xbd",),
            )

            # A genuinely empty capture must not reuse a preceding command's output.
            run_command(
                "isolation setup leaves a unique prior marker",
                "printf 'PTY_ISOLATION_PREVIOUS_ONLY\\n'",
                clipboard_dir,
                (b"PTY_ISOLATION_PREVIOUS_ONLY",),
            )
            run_command(
                "empty capture does not retain previous output",
                ":",
                clipboard_dir,
                (
                    b"The command `:` completed successfully (exit 0) "
                    b"and produced no visible output.",
                ),
                (b"PTY_ISOLATION_PREVIOUS_ONLY",),
            )

            run_command(
                "multiline silent command block names every command",
                "{\n"
                "printf -v CVB_TEST_ONE 'one'\n"
                "printf -v CVB_TEST_TWO 'two'\n"
                "printf -v CVB_TEST_THREE 'three'\n"
                "}",
                clipboard_dir,
                (
                    b"The command block finished with exit 0",
                    b"Commands observed:",
                    b"- printf -v CVB_TEST_ONE 'one'",
                    b"- printf -v CVB_TEST_TWO 'two'",
                    b"- printf -v CVB_TEST_THREE 'three'",
                    b"produced no visible output.",
                ),
            )

            # A bracketed command paste must reach the existing interactive
            # Bash session as ordinary newline-delimited input. Each command
            # gets its own capture, and shell state persists between lines.
            bracketed_before = len(clipboard_files(clipboard_dir))
            bracketed_commands = [
                "printf 'PTY_BRACKETED_1\\n'",
                "CVB_BRACKETED_VALUE=preserved",
                "printf 'PTY_BRACKETED_2_%s\\n' \"$CVB_BRACKETED_VALUE\"",
                "false",
                "printf 'PTY_BRACKETED_3\\n'",
            ]
            bracketed_body = ("\n".join(bracketed_commands) + "\n").encode()
            os.write(
                master,
                b"\x1b[200~" + bracketed_body + b"\x1b[201~",
            )
            bracketed_payloads = wait_for_payload(
                clipboard_dir, bracketed_before + 1
            )
            bracketed_payload = bracketed_payloads[bracketed_before]
            bracketed_expected = (
                b"Command 1/5: printf 'PTY_BRACKETED_1\\n'",
                b"PTY_BRACKETED_1",
                b"Command 2/5: CVB_BRACKETED_VALUE=preserved",
                b"The command `CVB_BRACKETED_VALUE=preserved` completed successfully",
                b"Command 3/5:",
                b"PTY_BRACKETED_2_preserved",
                b"Command 4/5: false",
                b"The command `false` failed (exit 1)",
                b"Command 5/5:",
                b"PTY_BRACKETED_3",
                b"Command block: 4 passed, 1 failed, 0 incomplete.",
            )
            check(
                "bracketed paste produces one complete command-block report",
                len(clipboard_files(clipboard_dir)) == bracketed_before + 1
                and all(item in bracketed_payload for item in bracketed_expected),
                bracketed_payload,
            )

            # A command paste may arrive in separate bursts. The ordinary
            # command buffer must not inherit the shorter patch-recognition
            # timeout while waiting for its closing bracketed-paste marker.
            delayed_before = len(clipboard_files(clipboard_dir))
            delayed_body = b"printf 'PTY_DELAYED_BRACKETED_PASTE\\n'\n"
            os.write(master, b"\x1b[200~" + delayed_body)
            time.sleep(2.5)
            os.write(master, b"\x1b[201~")
            delayed_payloads = wait_for_payload(
                clipboard_dir, delayed_before + 1
            )
            delayed_payload = delayed_payloads[delayed_before]
            check(
                "delayed bracketed paste produces one complete command-block report",
                len(clipboard_files(clipboard_dir)) == delayed_before + 1
                and all(item in delayed_payload for item in (
                    b"Command 1/1: printf 'PTY_DELAYED_BRACKETED_PASTE\\n'",
                    b"PTY_DELAYED_BRACKETED_PASTE",
                    b"Command block: 1 passed, 0 failed, 0 incomplete.",
                )),
                delayed_payload,
            )

            # Commands that span lines are grouped by the shell, not by CVB:
            # compound commands, comments, blank lines, heredocs, quoted
            # strings and backslash continuations each count once.
            multiline_before = len(clipboard_files(clipboard_dir))
            multiline_body = (
                "if true; then\n"
                "  printf 'PTY_ML_IF\\n'\n"
                "fi\n"
                "\n"
                "# a comment line\n"
                "cat <<PTY_EOF\n"
                "PTY_ML_HEREDOC\n"
                "\n"
                "PTY_EOF\n"
                "printf 'PTY_ML_%s\\n' \\\n"
                "  continued\n"
                "printf 'PTY_ML_QUOTE_%s\\n' 'one\n"
                "two'\n"
                "false\n"
                "printf 'PTY_ML_LAST\\n'\n"
            ).encode()
            os.write(master, b"\x1b[200~" + multiline_body + b"\x1b[201~")
            multiline_payloads = wait_for_payload(clipboard_dir, multiline_before + 1)
            multiline_payload = multiline_payloads[multiline_before]
            check(
                "multi-line commands in a pasted block are grouped by the shell",
                len(clipboard_files(clipboard_dir)) == multiline_before + 1
                and all(item in multiline_payload for item in (
                    b"Command 1/6:\n    if true; then\n      printf 'PTY_ML_IF",
                    b"PTY_ML_IF",
                    b"Command 2/6:\n    cat <<PTY_EOF\n    PTY_ML_HEREDOC\n",
                    b"PTY_ML_HEREDOC",
                    b"Command 3/6:\n    printf 'PTY_ML_%s",
                    b"PTY_ML_continued",
                    b"Command 4/6:\n    printf 'PTY_ML_QUOTE_%s",
                    b"PTY_ML_QUOTE_one\ntwo",
                    b"Command 5/6: false",
                    b"Exit status: 1 (FAIL)",
                    b"Command 6/6: printf 'PTY_ML_LAST",
                    b"Command block: 5 passed, 1 failed, 0 incomplete.",
                )),
                multiline_payload,
            )

            # Input the shell refuses to run is reported, not lost.
            refused_before = len(clipboard_files(clipboard_dir))
            os.write(
                master,
                b"\x1b[200~printf 'PTY_REFUSED_BEFORE\\n'\nfi\n"
                b"printf 'PTY_REFUSED_AFTER\\n'\n\x1b[201~",
            )
            refused_payloads = wait_for_payload(clipboard_dir, refused_before + 1)
            refused_payload = refused_payloads[refused_before]
            check(
                "a pasted line the shell refuses to run is reported",
                all(item in refused_payload for item in (
                    b"Command 2/3: fi",
                    b"The shell did not run this input",
                    b"PTY_REFUSED_AFTER",
                    b"Command block: 2 passed, 1 failed, 0 incomplete.",
                )),
                refused_payload,
            )

            # A paste that ends inside a compound command is reported at once.
            open_before = len(clipboard_files(clipboard_dir))
            os.write(
                master,
                b"\x1b[200~printf 'PTY_OPEN_FIRST\\n'\nif true; then\n\x1b[201~",
            )
            open_payloads = wait_for_payload(clipboard_dir, open_before + 1)
            open_payload = open_payloads[open_before]
            check(
                "a paste that ends inside a compound command is reported incomplete",
                all(item in open_payload for item in (
                    b"Command 1/2: printf 'PTY_OPEN_FIRST",
                    b"Command 2/2: if true; then",
                    b"Exit status: INCOMPLETE",
                    b"Command block: 1 passed, 0 failed, 1 incomplete.",
                )),
                open_payload,
            )
            os.write(master, b"\x03")
            drain_terminal()

            # Send several commands without waiting between them.
            burst_before = len(clipboard_files(clipboard_dir))
            burst_commands = [
                "printf 'PTY_BURST_1\\n'",
                "printf 'PTY_BURST_2\\n'",
                "printf 'PTY_BURST_3\\n'",
            ]
            os.write(
                master,
                ("\n".join(burst_commands) + "\n").encode("utf-8"),
            )
            burst_payloads = wait_for_payload(
                clipboard_dir, burst_before + len(burst_commands)
            )
            burst_payloads = burst_payloads[
                burst_before:burst_before + len(burst_commands)
            ]

            for index, payload in enumerate(burst_payloads, start=1):
                expected = f"PTY_BURST_{index}".encode()
                forbidden = [
                    f"PTY_BURST_{other}".encode()
                    for other in range(1, len(burst_commands) + 1)
                    if other != index
                ]
                check(
                    f"rapid command {index} captured separately and in order",
                    expected in payload
                    and all(marker not in payload for marker in forbidden),
                    payload,
                )

            # Stress capture with output much larger than a terminal screen.
            large_payload = run_command(
                "captures large terminal output markers",
                "printf 'PTY_LARGE_BEGIN\\n'; "
                "head -c 262144 /dev/zero | tr '\\000' 'X'; "
                "printf '\\nPTY_LARGE_END\\n'",
                clipboard_dir,
                (b"PTY_LARGE_BEGIN", b"PTY_LARGE_END"),
            )
            x_count = large_payload.count(b"X")
            check(
                "captures all large terminal output characters",
                x_count == 262144,
                f"expected 262144 X bytes, found {x_count}; "
                f"payload length={len(large_payload)} bytes",
            )

            run_command(
                "capture state resets after a large payload",
                "printf 'PTY_AFTER_LARGE_OK\\n'",
                clipboard_dir,
                (b"PTY_AFTER_LARGE_OK",),
                (b"PTY_LARGE_BEGIN", b"X" * 128),
            )

            # Interrupt a foreground command and require the shell to recover.
            before = len(clipboard_files(clipboard_dir))
            buffer.clear()
            os.write(
                master,
                b"printf 'PTY_INTERRUPT_READY\\n'; sleep 30\n",
            )
            read_until(START)
            read_until(b"PTY_INTERRUPT_READY")
            time.sleep(0.2)
            os.write(master, b"\x03")
            payloads = wait_for_payload(
                clipboard_dir, before + 1, timeout=10
            )
            interrupted_payload = payloads[before]
            check(
                "Ctrl+C interrupts foreground command",
                b"Terminal output:" in interrupted_payload,
                interrupted_payload,
            )

            run_command(
                "capture recovers after Ctrl+C",
                "printf 'PTY_AFTER_CTRL_C_OK\\n'",
                clipboard_dir,
                (b"PTY_AFTER_CTRL_C_OK",),
            )

            # Pasted command blocks are sent one line at a time, each only
            # when Bash reads input again. A program that discards pending
            # terminal input (sudo does; tcflush stands in for it here) or reads
            # stdin must never swallow the lines after it.
            def paste_block(lines):
                os.write(
                    master,
                    b"\x1b[200~" + ("\n".join(lines) + "\n").encode() + b"\x1b[201~",
                )

            def block_report(name, lines, expected, forbidden=(), timeout=15):
                drain_terminal()
                buffer.clear()
                before = len(clipboard_files(clipboard_dir))
                paste_block(lines)
                payload = wait_for_payload(clipboard_dir, before + 1, timeout=timeout)[before]
                check(
                    name,
                    all(item in payload for item in expected)
                    and all(item not in payload for item in forbidden),
                    payload,
                )
                return payload

            flush = (
                "python3 -c 'import termios, time; time.sleep(0.3); "
                "termios.tcflush(0, termios.TCIFLUSH)'"
            )
            block_report(
                "commands after a terminal-flushing program still run",
                [flush, "", "printf 'PTY_AFTER_FLUSH_%s\\n' ok", "printf 'PTY_FLUSH_LAST\\n'"],
                (
                    b"PTY_AFTER_FLUSH_ok",
                    b"PTY_FLUSH_LAST",
                    b"Command block: 3 passed, 0 failed, 0 incomplete.",
                ),
            )

            block_report(
                "a program reading stdin never receives the pending lines",
                [
                    "python3 -c 'import select, sys; r = select.select([sys.stdin], [], [], 1)[0]; "
                    "print(\"PTY_STDIN_\" + (\"EMPTY\" if not r else \"GOT_\" + sys.stdin.readline().strip()))'",
                    "printf 'PTY_AFTER_READ\\n'",
                ],
                (b"PTY_STDIN_EMPTY", b"PTY_AFTER_READ", b"2 passed, 0 failed"),
                (b"PTY_STDIN_GOT",),
            )

            # A prompt hook runs after END. Lines must wait for READY, which
            # the shell emits only after the hooks.
            run_command(
                "install a prompt hook that flushes terminal input",
                "CVB_SAVED_PROMPT_COMMAND=(\"python3 -c 'import termios; "
                "termios.tcflush(0, termios.TCIFLUSH)'\"); CVB_SAVED_PROMPT_IS_ARRAY=1",
                clipboard_dir,
                (b"produced no visible output",),
            )
            block_report(
                "commands survive a prompt hook that flushes terminal input",
                ["printf 'PTY_HOOK_1\\n'", "printf 'PTY_HOOK_2\\n'", "printf 'PTY_HOOK_3\\n'"],
                (b"PTY_HOOK_1", b"PTY_HOOK_2", b"PTY_HOOK_3", b"3 passed, 0 failed, 0 incomplete."),
            )
            # The flushing hook runs at every prompt: wait for it to finish
            # before typing, or it discards the typed line (as designed).
            drain_terminal(0.5)
            run_command(
                "remove the flushing prompt hook",
                "CVB_SAVED_PROMPT_COMMAND=(); CVB_SAVED_PROMPT_IS_ARRAY=0",
                clipboard_dir,
                (b"produced no visible output",),
            )

            order_lines = [f"printf 'PTY_ORDER_%02d\\n'" for index in range(1, 31)]
            order_lines = [line.replace("%02d", f"{i:02d}") for i, line in enumerate(order_lines, 1)]
            order_payload = block_report(
                "a large block runs every command exactly once and in order",
                ["sleep 0.2"] + order_lines,
                (b"Command block: 31 passed, 0 failed, 0 incomplete.",),
            )
            order_positions = [
                order_payload.find(f"PTY_ORDER_{i:02d}\n".encode()) for i in range(1, 31)
            ]
            check(
                "large block output appears once per command, in order",
                all(position >= 0 for position in order_positions)
                and order_positions == sorted(order_positions)
                and all(
                    order_payload.count(f"PTY_ORDER_{i:02d}\n".encode()) == 1
                    for i in range(1, 31)
                ),
                order_positions,
            )

            # Ctrl+C cancels the lines not yet sent.
            drain_terminal()
            buffer.clear()
            before = len(clipboard_files(clipboard_dir))
            paste_block(["printf 'PTY_CANCEL_FIRST\\n'; sleep 30", "printf 'PTY_CANCEL_NEVER\\n'"])
            read_until(b"PTY_CANCEL_FIRST")
            time.sleep(0.2)
            os.write(master, b"\x03")
            cancel_payload = wait_for_payload(clipboard_dir, before + 1, timeout=10)[before]
            check(
                "Ctrl+C cancels the unsent lines of a pasted block",
                b"PTY_CANCEL_FIRST" in cancel_payload
                and b"Not started, cancelled with Ctrl+C (1 lines):" in cancel_payload
                and b"Command 2/" not in cancel_payload,
                cancel_payload,
            )
            drain_terminal(0.5)
            check(
                "a cancelled line never runs",
                b"PTY_CANCEL_NEVER\r\n" not in bytes(buffer)
                or bytes(buffer).count(b"PTY_CANCEL_NEVER") == 0,
                bytes(buffer)[-300:],
            )

            # Ctrl+C at a continuation prompt inside the block.
            drain_terminal()
            buffer.clear()
            before = len(clipboard_files(clipboard_dir))
            paste_block(["for value in 1 2; do", "  sleep 30", "done", "printf 'PTY_LOOP_NEVER\\n'"])
            read_until(b"\x1b]777;CVB;START\x07")
            time.sleep(0.2)
            os.write(master, b"\x03")
            loop_payload = wait_for_payload(clipboard_dir, before + 1, timeout=10)[before]
            check(
                "Ctrl+C in a pasted loop cancels the rest of the block",
                b"Not started, cancelled with Ctrl+C (1 lines):\n    printf 'PTY_LOOP_NEVER" in loop_payload,
                loop_payload,
            )

            run_command(
                "capture recovers after a cancelled block",
                "printf 'PTY_AFTER_BLOCK_CANCEL\\n'",
                clipboard_dir,
                (b"PTY_AFTER_BLOCK_CANCEL",),
            )

            # A paste recognized while a block is still between lines (here: a
            # slow prompt hook runs after END, before READY) is refused,
            # visibly, and never mixed into the waiting lines.
            run_command(
                "install a slow prompt hook",
                "CVB_SAVED_PROMPT_COMMAND=('sleep 1'); CVB_SAVED_PROMPT_IS_ARRAY=1",
                clipboard_dir,
                (b"produced no visible output",),
            )
            drain_terminal()
            buffer.clear()
            before = len(clipboard_files(clipboard_dir))
            paste_block(["printf 'PTY_FIRST_BLOCK_1\\n'", "printf 'PTY_FIRST_BLOCK_2\\n'"])
            read_until(b"PTY_FIRST_BLOCK_1")
            read_until(END_PREFIX)
            paste_block(["printf 'PTY_SECOND_BLOCK\\n'"])
            read_until(b"a pasted command block is still running")
            check(
                "the refusal note shows no escaped control characters",
                b"\\u{" not in bytes(buffer),
                bytes(buffer)[-300:],
            )
            first_payload = wait_for_payload(clipboard_dir, before + 1, timeout=10)[before]
            drain_terminal(1.5)
            check(
                "a second paste during a running block is refused",
                b"PTY_FIRST_BLOCK_2" in first_payload
                and b"PTY_SECOND_BLOCK" not in first_payload
                and b"2 passed, 0 failed, 0 incomplete." in first_payload
                and len(clipboard_files(clipboard_dir)) == before + 1,
                first_payload,
            )
            drain_terminal(1.5)
            run_command(
                "remove the slow prompt hook",
                "CVB_SAVED_PROMPT_COMMAND=(); CVB_SAVED_PROMPT_IS_ARRAY=0",
                clipboard_dir,
                (b"produced no visible output",),
            )

            # A clipboard outage is shown once, while the shell is at its
            # prompt, instead of output silently not being copied.
            def type_and_wait(command):
                drain_terminal()
                buffer.clear()
                os.write(master, command.encode() + b"\n")
                read_until_end_marker()

            outage_note = b"CVB: output was not copied: cvb-service has no Wayland clipboard connection"
            service.fail_writes = True
            try:
                type_and_wait("printf 'PTY_OUTAGE_1\\n'")
                try:
                    read_until(outage_note, timeout=5)
                    shown = True
                except TimeoutError:
                    shown = False
                check(
                    "a rejected clipboard write is reported on screen",
                    shown and b"\\u{" not in bytes(buffer),
                    bytes(buffer)[-300:],
                )

                type_and_wait("printf 'PTY_OUTAGE_2\\n'")
                drain_terminal(0.5)
                check(
                    "the same outage is reported only once",
                    outage_note not in bytes(buffer),
                    bytes(buffer)[-300:],
                )
            finally:
                service.fail_writes = False

            run_command(
                "capture works again after the outage",
                "printf 'PTY_AFTER_OUTAGE\\n'",
                clipboard_dir,
                (b"PTY_AFTER_OUTAGE",),
            )

            service.fail_writes = True
            try:
                type_and_wait("printf 'PTY_OUTAGE_3\\n'")
                try:
                    read_until(outage_note, timeout=5)
                    shown = True
                except TimeoutError:
                    shown = False
                check("a new outage after recovery is reported again", shown, bytes(buffer)[-300:])
            finally:
                service.fail_writes = False
            drain_terminal(0.3)

            # Service gone, then back: the waiting output is copied soon after
            # the service starts, with no action from the user.
            service.stop()
            try:
                drain_terminal()
                buffer.clear()
                before = len(clipboard_files(clipboard_dir))
                os.write(master, b"printf 'PTY_WHILE_SERVICE_DOWN\\n'\n")
                read_until_end_marker()
                try:
                    read_until(b"cvb-service is not running", timeout=5)
                    unreachable_shown = True
                except TimeoutError:
                    unreachable_shown = False
                check(
                    "a stopped service is reported on screen",
                    unreachable_shown and b"\\u{" not in bytes(buffer),
                    bytes(buffer)[-300:],
                )
            finally:
                service = FakeClipboardService(runtime, clipboard_dir)
            try:
                waiting = wait_for_payload(clipboard_dir, before + 1, timeout=5)[before]
            except TimeoutError:
                waiting = None
            check(
                "output waiting for the service is copied soon after it starts",
                waiting is not None and b"PTY_WHILE_SERVICE_DOWN" in waiting,
                waiting,
            )

            run_command(
                "silent failure reports its nonzero exit status",
                "false",
                clipboard_dir,
                (b"The command `false` failed (exit 1)",),
            )

            run_command(
                "capture recovers after failed command",
                "printf 'PTY_AFTER_FAILURE_OK\\n'",
                clipboard_dir,
                (b"PTY_AFTER_FAILURE_OK",),
            )

            # Skip list: CVB creates it on first start with `cd` listed.
            skip_file = cvb_config / "skip"
            check(
                "skip list is created with cd listed",
                skip_file.is_file()
                and "cd" in skip_file.read_text().splitlines(),
                skip_file.read_text() if skip_file.is_file() else "missing",
            )

            run_command(
                "skip setup leaves a unique prior capture",
                "printf 'PTY_SKIP_PREVIOUS\\n'",
                clipboard_dir,
                (b"PTY_SKIP_PREVIOUS",),
            )
            skip_before = len(clipboard_files(clipboard_dir))
            run_skipped(
                "listed silent command does not touch the clipboard",
                "cd /",
                clipboard_dir,
            )
            # The command's format string is `PTY_SKIP_%s`, so the expected
            # `PTY_SKIP_NEXT` can only come from real command output, never
            # from an echoed command line.
            run_command(
                "skip sentinel is the next capture",
                "printf 'PTY_SKIP_%s\\n' NEXT",
                clipboard_dir,
                (b"PTY_SKIP_NEXT",),
                (b"The command completed successfully", b"%s"),
            )
            check(
                "listed silent command adds no capture",
                len(clipboard_files(clipboard_dir)) == skip_before + 1,
                len(clipboard_files(clipboard_dir)) - skip_before,
            )

            run_command(
                "listed command that fails captures its error",
                "cd /cvb-no-such-directory",
                clipboard_dir,
                (b"No such file or directory",),
                (b"The command failed",),
            )

            run_command(
                "listed command followed by unlisted command is captured",
                "cd / && printf 'PTY_SKIP_MIXED\\n'",
                clipboard_dir,
                (b"PTY_SKIP_MIXED",),
            )

            run_command(
                "unlisted silent command still captures the marker",
                "true",
                clipboard_dir,
                (b"The command `true` completed successfully",),
            )

            # Edits to the skip list apply to the running session.
            skip_file.write_text("# nothing skipped\n")
            run_command(
                "removed entry is captured again",
                "cd /",
                clipboard_dir,
                (b"The command `cd /", b"completed successfully (exit 0)"),
            )
            skip_file.write_text("cd\n")

            fixture = work / "bridge-fixture.txt"
            fixture.write_bytes(b"PTY_FILE_BRIDGE_OK\n")
            run_command(
                "file bridge crosses the control channel",
                f"cvb {fixture}",
                clipboard_dir,
                (b"PTY_FILE_BRIDGE_OK",),
            )

            # `cvb repaste` copies the last clipboard content again; its own
            # (empty) output is not captured in its place.
            first = run_command(
                "repaste setup: a capture to repeat",
                "printf 'PTY_REPASTE_SOURCE\\n'",
                clipboard_dir,
                (b"PTY_REPASTE_SOURCE",),
            )
            again = run_command(
                "repaste copies the last content again",
                "cvb repaste",
                clipboard_dir,
                (b"PTY_REPASTE_SOURCE",),
                forbidden=(b"cvb repaste",),
            )
            check("repaste repeats the exact bytes", again == first, again)
            third = run_command(
                "repaste is repeatable",
                "cvb repaste",
                clipboard_dir,
                (b"PTY_REPASTE_SOURCE",),
            )
            check("repeated repaste keeps the same bytes", third == first, third)

            # Phase 4: Ctrl+C at an empty primary prompt copies the last output
            # again; everywhere else it keeps its normal meaning.
            READY = b"\x1b]777;CVB;READY\x07"

            def at_prompt():
                drain_terminal(0.3)
                buffer.clear()

            def ctrl_c_copies(name, before_keys=b""):
                at_prompt()
                before = len(clipboard_files(clipboard_dir))
                if before_keys:
                    os.write(master, before_keys)
                    drain_terminal(0.2)
                os.write(master, b"\x03")
                try:
                    payload = wait_for_payload(clipboard_dir, before + 1, timeout=5)[before]
                except TimeoutError:
                    payload = None
                check(name, payload == first, (payload, bytes(buffer)[-400:]))

            def ctrl_c_does_not_copy(name, before_keys=b""):
                at_prompt()
                before = len(clipboard_files(clipboard_dir))
                if before_keys:
                    os.write(master, before_keys)
                    drain_terminal(0.2)
                os.write(master, b"\x03")
                drain_terminal(1.0)
                check(
                    name,
                    len(clipboard_files(clipboard_dir)) == before
                    and b"copied the last output again" not in bytes(buffer),
                    bytes(buffer)[-200:],
                )

            ctrl_c_copies("Ctrl+C at an empty primary prompt copies the last output again")
            check(
                "Ctrl+C repaste is announced on screen",
                b"CVB: copied the last output again" in bytes(buffer)
                and b"\\u{" not in bytes(buffer),
                bytes(buffer)[-200:],
            )
            ctrl_c_copies("Ctrl+C repaste is repeatable")

            ctrl_c_does_not_copy(
                "Ctrl+C with typed text cancels the line instead", b"echo PTY_TYPED_NOT_RUN"
            )
            run_command(
                "the cancelled line did not run",
                "printf 'PTY_AFTER_TYPED_CTRL_C\\n'",
                clipboard_dir,
                (b"PTY_AFTER_TYPED_CTRL_C",),
                (b"PTY_TYPED_NOT_RUN",),
            )
            first = run_command(
                "Ctrl+C repaste source",
                "printf 'PTY_CTRL_C_SOURCE\\n'",
                clipboard_dir,
                (b"PTY_CTRL_C_SOURCE",),
            )
            ctrl_c_does_not_copy("Ctrl+C on a recalled history line cancels it", b"\x1b[A")
            ctrl_c_copies("an emptied line counts as empty", b"abc\x15")

            # An empty continuation prompt is not the primary prompt.
            at_prompt()
            before = len(clipboard_files(clipboard_dir))
            os.write(master, b"if true; then\n")
            read_until(b"\x1b]777;CVB;CONT\x07")
            drain_terminal(0.2)
            os.write(master, b"\x03")
            drain_terminal(1.0)
            check(
                "Ctrl+C at an empty continuation prompt keeps its normal meaning",
                b"copied the last output again" not in bytes(buffer),
                bytes(buffer)[-200:],
            )
            run_command(
                "the shell is back at the primary prompt after that Ctrl+C",
                "printf 'PTY_AFTER_CONT_CTRL_C\\n'",
                clipboard_dir,
                (b"PTY_AFTER_CONT_CTRL_C",),
            )
            first = run_command(
                "Ctrl+C repaste source after continuation test",
                "printf 'PTY_CTRL_C_SOURCE_2\\n'",
                clipboard_dir,
                (b"PTY_CTRL_C_SOURCE_2",),
            )

            # Vi editing mode, empty line in command mode.
            run_command("switch to vi mode", "set -o vi", clipboard_dir, (b"",))
            first = run_command(
                "Ctrl+C repaste source in vi mode",
                "printf 'PTY_CTRL_C_VI\\n'",
                clipboard_dir,
                (b"PTY_CTRL_C_VI",),
            )
            ctrl_c_copies("Ctrl+C at an empty prompt works in vi command mode", b"\x1b")
            run_command("switch back to emacs mode", "set -o emacs", clipboard_dir, (b"",))

            # A Ctrl+C typed right behind other keys is ordinary.
            at_prompt()
            before = len(clipboard_files(clipboard_dir))
            os.write(master, b"x\x03")
            drain_terminal(1.0)
            check(
                "Ctrl+C that arrives together with other keys is ordinary",
                len(clipboard_files(clipboard_dir)) == before,
                bytes(buffer)[-200:],
            )

            # Preserve the normal shell-exit regression before starting a
            # second session dedicated to interrupted command-block teardown.
            os.write(master, b"exit\n")
            deadline = time.monotonic() + 10
            status = None
            while time.monotonic() < deadline:
                result = os.waitpid(child_pid, os.WNOHANG)
                if result[0]:
                    status = os.waitstatus_to_exitcode(result[1])
                    child_pid = None
                    break
                time.sleep(0.05)

            check("interactive session exits cleanly", status == 0, status)
            os.close(master)
            master = None

            pid, master_fd = pty.fork()
            if pid == 0:
                os.execve(str(binary), [str(binary)], env)

            child_pid = pid
            master = master_fd
            fcntl.ioctl(master, 0x5414, struct.pack("HHHH", 24, 80, 0, 0))
            buffer.clear()
            read_until_end_marker()
            # The acting terminal reports focus for this session too: an
            # unfocused session retains the report below instead of
            # publishing it.
            os.write(master, b"\x1b[I")
            time.sleep(0.1)

            # The DEBUG trap publishes metadata before exec replaces Bash.
            incomplete_before = len(clipboard_files(clipboard_dir))
            incomplete_commands = [
                "printf 'PTY_INCOMPLETE_FIRST\\n'",
                "exec sleep 30",
            ]
            os.write(
                master,
                b"\x1b[200~"
                + ("\n".join(incomplete_commands) + "\n").encode()
                + b"\x1b[201~",
            )
            read_until(START)
            read_until(b"PTY_INCOMPLETE_FIRST")
            read_until(
                b"\x1b]777;CVB;COMMAND;6578656320736c656570203330\x07"
            )
            time.sleep(0.2)
            os.write(master, b"\x03")

            incomplete_payloads = wait_for_payload(
                clipboard_dir, incomplete_before + 1, timeout=10
            )
            incomplete_payload = incomplete_payloads[incomplete_before]
            check(
                "interrupted command block reports completed and incomplete commands",
                all(item in incomplete_payload for item in (
                    b"Command 1/2: printf 'PTY_INCOMPLETE_FIRST\\n'",
                    b"PTY_INCOMPLETE_FIRST",
                    b"Exit status: 0 (PASS)",
                    b"Command 2/2: exec sleep 30",
                    b"Exit status: INCOMPLETE",
                    b"Command block: 1 passed, 0 failed, 1 incomplete.",
                )),
                incomplete_payload,
            )

            deadline = time.monotonic() + 10
            status = None
            while time.monotonic() < deadline:
                result = os.waitpid(child_pid, os.WNOHANG)
                if result[0]:
                    status = os.waitstatus_to_exitcode(result[1])
                    child_pid = None
                    break
                time.sleep(0.05)

            check("interrupted interactive session exits", status is not None, status)

        except Exception as error:
            diagnostic = bytes(buffer).decode("utf-8", "replace")
            details = f"{error}\n{diagnostic}"
            prerequisite_markers = (
                "libinput",
                "udev context",
                "seat0",
            )

            if passed == 0 and any(
                marker in details.lower()
                for marker in prerequisite_markers
            ):
                print(
                    "SKIP: interactive PTY unavailable because libinput "
                    "could not initialize."
                )
                print(details[-2000:])
                return 0

            check("PTY harness completed", False, details[-2000:])

        finally:
            if child_pid is not None:
                try:
                    os.kill(child_pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                try:
                    os.waitpid(child_pid, 0)
                except ChildProcessError:
                    pass
            if master is not None:
                os.close(master)
            service.stop()

    print(f"\n{passed} passed, {failed} failed", flush=True)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
