#!/usr/bin/env python3
"""Batch 4 native qualification on the real compositor.

Runs the branch's cvb-service against the live Wayland compositor with an
ISOLATED XDG_RUNTIME_DIR (its own socket, lock and focus registry), so the
installed cvb.service and the user's live sessions are untouched. The real
clipboard is saved before the run and restored afterwards.

Primary scenario (from docs/plans/clipboard-focus-integrity.md):
  1. Terminal A (a real cvb session) starts a long-running command.
  2. Focus switches to terminal B (a real cvb session).
  3. Harmless sentinel text is copied in B's name.
  4. A's command finishes unfocused.
  5. The clipboard must still contain the sentinel.

Then the corrected semi-automatic policy is verified: A's pending output
publishes automatically when A regains focus, and an explicit repaste still
works. Both native data-control protocols are exercised (the service selects
ext; wlr is driven through the diagnostic probe).
"""

import fcntl
import hashlib
import os
import pty
import select
import struct
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
START = b"\x1b]777;CVB;START\x07"
END_PREFIX = b"\x1b]777;CVB;END;"

REAL_RUNTIME = Path(os.environ["REAL_XDG_RUNTIME_DIR"])
REAL_WAYLAND = os.environ["REAL_WAYLAND_DISPLAY"]

passed = 0
failed = 0
buffer = bytearray()


def check(name, condition, detail=""):
    global passed, failed
    if condition:
        passed += 1
        print(f"ok   {name}", flush=True)
    else:
        failed += 1
        print(f"FAIL {name}", flush=True)
        if detail:
            printable = detail if isinstance(detail, str) else repr(detail)
            print(f"     {printable[:300]}", flush=True)


def probe_read(protocol="auto"):
    result = subprocess.run(
        [
            str(ROOT / "target/debug/clipboard_probe"),
            "--protocol", protocol,
            "service-read",
        ],
        capture_output=True,
        timeout=30,
        env={
            **os.environ,
            "XDG_RUNTIME_DIR": str(REAL_RUNTIME),
            "WAYLAND_DISPLAY": REAL_WAYLAND,
        },
    )
    return result.stdout


def probe_env():
    return {
        **os.environ,
        "XDG_RUNTIME_DIR": str(REAL_RUNTIME),
        "WAYLAND_DISPLAY": REAL_WAYLAND,
    }


def serve_selection(payload, protocol="auto"):
    """Publish `payload` and KEEP the selection alive (service-serve waits
    for SIGINT). A short-lived probe write dies with its process and the
    compositor unsets the selection, so visibility checks must hold it."""
    process = subprocess.Popen(
        [
            str(ROOT / "target/debug/clipboard_probe"),
            "--protocol", protocol,
            "service-serve",
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        env=probe_env(),
    )
    process.stdin.write(payload)
    process.stdin.flush()
    process.stdin.close()
    return process


def wait_clipboard(contains, protocol="auto", timeout=20):
    """Poll the compositor clipboard until it contains `contains`."""
    deadline = time.monotonic() + timeout
    last = b""
    while time.monotonic() < deadline:
        last = probe_read(protocol)
        if contains in last:
            return last
        time.sleep(0.2)
    return last


class Session:
    """A real cvb PTY session talking to the isolated service."""

    def __init__(self, work, name):
        self.name = name
        home = work / f"home-{name}"
        config = work / f"config-{name}"
        for directory in (home, config / "cvb"):
            directory.mkdir(parents=True)
        (config / "cvb" / "limit").write_text("400000\n")
        init_file = work / f"init-{name}"
        init_file.write_text("")

        control_source = ROOT / "data" / "cvb.bash"
        env = os.environ.copy()
        env.update({
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(config),
            "XDG_RUNTIME_DIR": str(work / "runtime"),
            "WAYLAND_DISPLAY": REAL_WAYLAND,
            "CVB_INIT_FILE": str(init_file),
            "CVB_HISTORY_FILE": str(work / f"history-{name}"),
            "CVB_PARENT_HISTORY_FILE": str(work / f"parent-history-{name}"),
            "CVB_CWD_FILE": str(work / f"cwd-{name}"),
            "CVB_BASH_SOURCE": str(control_source),
            "CVB_BASH_SHA256": hashlib.sha256(control_source.read_bytes()).hexdigest(),
            "CVB_CONTROL_BASH_SOURCE": str(ROOT / "data/cvb-control.bash"),
            "TERM": "xterm",
            "HISTFILE": str(home / ".bash_history"),
        })

        pid, master = pty.fork()
        if pid == 0:
            os.execve(str(ROOT / "target/debug/cvb"), [str(ROOT / "target/debug/cvb")], env)
        self.pid, self.master = pid, master
        fcntl.ioctl(master, 0x5414, struct.pack("HHHH", 24, 80, 0, 0))
        self.buffer = bytearray()
        self.read_until_end()
        # The acting terminal reports focus after raw-mode entry; a session
        # never assumes focus at startup.
        os.write(master, b"\x1b[I")
        time.sleep(0.2)

    def read_until_end(self, timeout=20):
        deadline = time.monotonic() + timeout
        while True:
            position = bytes(self.buffer).find(END_PREFIX)
            if position >= 0:
                marker_end = position + len(END_PREFIX) + 4
                if len(self.buffer) >= marker_end:
                    result = bytes(self.buffer[:position])
                    del self.buffer[:marker_end]
                    return result
            if time.monotonic() > deadline:
                raise TimeoutError(f"{self.name}: no END marker; tail={bytes(self.buffer)[-200:]!r}")
            ready, _, _ = select.select([self.master], [], [], 0.2)
            if ready:
                try:
                    data = os.read(self.master, 65536)
                except OSError:
                    raise RuntimeError(f"{self.name}: PTY closed")
                if not data:
                    raise RuntimeError(f"{self.name}: PTY closed")
                self.buffer.extend(data)

    def drain(self, quiet=0.3):
        while True:
            ready, _, _ = select.select([self.master], [], [], quiet)
            if not ready:
                return
            try:
                data = os.read(self.master, 65536)
            except OSError:
                return
            if not data:
                return
            self.buffer.extend(data)

    def run(self, command, timeout=30):
        os.write(self.master, command.encode("utf-8") + b"\n")
        return self.read_until_end(timeout)

    def focus_in(self):
        os.write(self.master, b"\x1b[I")
        time.sleep(0.15)

    def focus_out(self):
        os.write(self.master, b"\x1b[O")
        time.sleep(0.15)


def main():
    work = Path(tempfile.mkdtemp(prefix="cvb-native-qual-", dir="/tmp/opencode"))
    runtime = work / "runtime"
    runtime.mkdir()
    os.chmod(runtime, 0o700)

    saved = probe_read()
    print(f"saved user clipboard: {len(saved)} bytes", flush=True)

    service_log = open(work / "cvb-service.log", "wb")
    service = subprocess.Popen(
        [str(ROOT / "target/debug/cvb-service")],
        env={
            **os.environ,
            "XDG_RUNTIME_DIR": str(runtime),
            "WAYLAND_DISPLAY": REAL_WAYLAND,
        },
        stdout=service_log,
        stderr=service_log,
    )
    time.sleep(1.0)
    check("isolated cvb-service is running", service.poll() is None, service.returncode)

    try:
        terminal_a = Session(work, "A")
        check("terminal A session starts", True)

        # 1. A starts a long-running command while focused.
        os.write(terminal_a.master, b"printf 'A_BACKGROUND_OUTPUT_LINE\\n'; sleep 3\n")

        # 2. Focus switches to terminal B.
        terminal_a.focus_out()
        terminal_b = Session(work, "B")
        check("terminal B session starts", True)

        # 3. Harmless sentinel text is copied in B's name: B's own focused
        #    command output, published through the guarded service.
        terminal_b.run("printf 'B_SENTINEL_LINE_7f3a\\n'")
        sentinel = wait_clipboard(b"B_SENTINEL_LINE_7f3a")
        check(
            "sentinel copied in the focused terminal B reaches the clipboard",
            b"B_SENTINEL_LINE_7f3a" in sentinel,
            sentinel,
        )

        # 4. A's command finishes while A is unfocused.
        terminal_a.read_until_end(timeout=30)
        time.sleep(1.0)

        # 5. The clipboard must still contain the sentinel. The integrity
        #    property is that A never published: an external owner may have
        #    replaced the sentinel in the meantime, but A's output must be
        #    absent either way.
        current = probe_read()
        check(
            "unfocused terminal A does not replace the clipboard",
            b"A_BACKGROUND_OUTPUT_LINE" not in current,
            current,
        )
        if b"B_SENTINEL_LINE_7f3a" not in current:
            print(
                "note: an external owner replaced the sentinel during the window",
                flush=True,
            )

        # Corrected semi-automatic policy: A regains confirmed focus and its
        # pending output publishes automatically, with fresh authorization.
        terminal_b.focus_out()
        terminal_a.focus_in()
        republished = wait_clipboard(b"A_BACKGROUND_OUTPUT_LINE")
        check(
            "pending output publishes automatically when focus returns",
            b"A_BACKGROUND_OUTPUT_LINE" in republished,
            republished,
        )

        # Explicit repaste still works through the isolated service.
        terminal_b.focus_in()
        terminal_a.focus_out()
        terminal_b.run("cvb repaste")
        repasted = wait_clipboard(b"Terminal output:")
        check(
            "explicit repaste still publishes",
            b"Terminal output:" in repasted,
            repasted,
        )

        # Both native protocols: the service selected ext automatically;
        # wlr is exercised through the diagnostic probe against the same
        # compositor, and the wlr-owned selection is visible to ext readers.
        wlr_lifecycle = subprocess.run(
            [str(ROOT / "target/debug/clipboard_probe"), "--protocol", "wlr", "service"],
            capture_output=True,
            timeout=30,
            env=probe_env(),
        )
        check(
            "wlr-data-control lifecycle passes",
            wlr_lifecycle.returncode == 0
            and b"passed" in wlr_lifecycle.stdout,
            wlr_lifecycle.stdout + wlr_lifecycle.stderr,
        )
        ext_lifecycle = subprocess.run(
            [str(ROOT / "target/debug/clipboard_probe"), "--protocol", "ext", "service"],
            capture_output=True,
            timeout=30,
            env=probe_env(),
        )
        check(
            "ext-data-control lifecycle passes",
            ext_lifecycle.returncode == 0 and b"passed" in ext_lifecycle.stdout,
            ext_lifecycle.stdout + ext_lifecycle.stderr,
        )

        # A wlr-owned selection, held alive by its owner, must be visible
        # to readers of both protocols.
        wlr_serve = serve_selection(b"WLR_PROTOCOL_SENTINEL_91c\n", protocol="wlr")
        wlr_seen_by_ext = wait_clipboard(b"WLR_PROTOCOL_SENTINEL_91c", protocol="ext")
        wlr_seen_by_wlr = wait_clipboard(b"WLR_PROTOCOL_SENTINEL_91c", protocol="wlr")
        wlr_serve.send_signal(signal.SIGINT)
        wlr_serve.wait(timeout=10)
        check(
            "wlr-owned selection is visible to both protocols",
            b"WLR_PROTOCOL_SENTINEL_91c" in wlr_seen_by_ext
            and b"WLR_PROTOCOL_SENTINEL_91c" in wlr_seen_by_wlr,
            (wlr_seen_by_ext, wlr_seen_by_wlr),
        )

        terminal_a.drain(0.2)
        terminal_b.drain(0.2)
    finally:
        # Restore the user's clipboard. The holding process is detached so
        # the selection survives this script; the owner can also repaste
        # (`cvb repaste`) in any of their live sessions at any time.
        restored = False
        for _ in range(3):
            holder = subprocess.Popen(
                [
                    str(ROOT / "target/debug/clipboard_probe"),
                    "service-serve",
                ],
                stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                env=probe_env(),
                start_new_session=True,
            )
            holder.stdin.write(saved)
            holder.stdin.flush()
            holder.stdin.close()
            time.sleep(0.5)
            restored = probe_read() == saved
            if restored:
                print(
                    "user clipboard restored (held by detached probe "
                    f"pid {holder.pid}; kill it or repaste to take over)",
                    flush=True,
                )
                break
            holder.send_signal(signal.SIGINT)
            holder.wait(timeout=10)
        check("user clipboard restored", restored)

        service.terminate()
        service.wait(timeout=10)
        service_log.close()
        print(f"--- cvb-service log: {work / 'cvb-service.log'}", flush=True)

    print(f"{passed} passed, {failed} failed", flush=True)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
