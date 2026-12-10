"""Authenticated in-memory clipboard service for integration tests.

This deliberately implements only the CVB IPC operations exercised by tests.
It implements the native service IPC contract directly without requiring Wayland.
"""

import hashlib
import os
import socket
import struct
import threading


def clipboard_files(directory):
    return sorted(directory.glob("capture-*.bin"))


def publish_clipboard(directory, contents):
    files = clipboard_files(directory)
    path = directory / f"capture-{len(files) + 1:03}.bin"
    # Write under a name the readers do not match, then rename: a reader
    # polling for new captures must never see a created-but-empty file.
    temporary = directory / f".{path.name}.tmp"
    temporary.write_bytes(contents)
    temporary.rename(path)
    return path


def read_exact(stream, length):
    contents = bytearray()
    while len(contents) < length:
        chunk = stream.recv(length - len(contents))
        if not chunk:
            raise EOFError("clipboard client disconnected")
        contents.extend(chunk)
    return bytes(contents)


def read_ipc_frame(stream):
    header = read_exact(stream, 20)
    magic, version, operation, request_id, length = struct.unpack(">4sHHQI", header)
    if magic != b"CVBI" or version != 1 or length > 64 * 1024:
        raise ValueError("invalid CVB IPC frame")
    return operation, request_id, read_exact(stream, length)


def send_ipc_frame(stream, operation, request_id, payload):
    header = struct.pack(">4sHHQI", b"CVBI", 1, operation, request_id, len(payload))
    stream.sendall(header + payload)


class FakeClipboardService:
    """Small authenticated IPC peer for PTY/CLI tests; no Wayland required."""

    def __init__(self, runtime, clipboard_dir, fail_writes=False):
        self.path = runtime / "cvb" / "service" / "cvb.sock"
        self.path.parent.mkdir(parents=True, exist_ok=True)
        os.chmod(self.path.parent, 0o700)
        self.clipboard_dir = clipboard_dir
        self.fail_writes = fail_writes
        self.lock = threading.Lock()
        self.own_path = None
        self.displaced = None
        self.published_digest = None
        self.next_session = 1
        self.stopping = threading.Event()
        self.connections = set()
        self.listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.listener.bind(str(self.path))
        os.chmod(self.path, 0o600)
        self.listener.listen()
        self.listener.settimeout(0.2)
        self.thread = threading.Thread(target=self._serve, daemon=True)
        self.thread.start()

    def _serve(self):
        while not self.stopping.is_set():
            try:
                stream, _ = self.listener.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with self.lock:
                self.connections.add(stream)
            threading.Thread(target=self._handle, args=(stream,), daemon=True).start()

    @staticmethod
    def _digest(contents):
        if contents.endswith(b"\r\n"):
            contents = contents[:-2]
        elif contents.endswith(b"\n"):
            contents = contents[:-1]
        return hashlib.sha256(contents).digest()

    def _publish(self, contents):
        with self.lock:
            files = clipboard_files(self.clipboard_dir)
            previous_path = files[-1] if files else None
            if previous_path != self.own_path:
                self.displaced = previous_path.read_bytes() if previous_path else None
                if not self.displaced:
                    self.displaced = None
            path = publish_clipboard(self.clipboard_dir, contents)
            self.own_path = path
            self.published_digest = self._digest(contents)
            return path

    def _restore(self, digest):
        with self.lock:
            files = clipboard_files(self.clipboard_dir)
            selected = files[-1] if files else None
            if (
                digest != self.published_digest
                or selected != self.own_path
                or self.displaced is None
            ):
                return
            publish_clipboard(self.clipboard_dir, self.displaced)
            self.own_path = None
            self.published_digest = None
            self.displaced = None

    def _read_current(self):
        with self.lock:
            files = clipboard_files(self.clipboard_dir)
            return files[-1].read_bytes() if files else None

    def _handle(self, stream):
        token = os.urandom(32)
        try:
            with stream:
                operation, request_id, payload = read_ipc_frame(stream)
                if operation != 1 or payload:
                    return
                with self.lock:
                    session_id = self.next_session
                    self.next_session += 1
                registration = struct.pack(">HHQ", 0, 1, session_id) + token
                send_ipc_frame(stream, 0x8001, request_id, registration)

                while not self.stopping.is_set():
                    operation, request_id, payload = read_ipc_frame(stream)
                    if operation == 4:
                        if payload != token:
                            send_ipc_frame(
                                stream, 0x8004, request_id, struct.pack(">HI", 3, 0)
                            )
                            continue
                        contents = self._read_current()
                        length = 0xFFFFFFFF if contents is None else len(contents)
                        send_ipc_frame(
                            stream, 0x8004, request_id, struct.pack(">HI", 0, length)
                        )
                        if contents is not None:
                            for index, offset in enumerate(range(0, len(contents), 60 * 1024)):
                                chunk = (
                                    struct.pack(">I", index)
                                    + contents[offset:offset + 60 * 1024]
                                )
                                send_ipc_frame(stream, 0x8004, request_id, chunk)
                    elif operation == 5:
                        if len(payload) != 37 or payload[:32] != token:
                            send_ipc_frame(
                                stream, 0x8005, request_id, struct.pack(">H", 3)
                            )
                            continue
                        declared = struct.unpack(">I", payload[32:36])[0]
                        # Publication intent: 0 automatic, 1 explicit (a
                        # deliberate user action). Unknown values are a
                        # protocol error, matching the real service.
                        intent = payload[36]
                        if intent not in (0, 1):
                            send_ipc_frame(
                                stream, 0x8005, request_id, struct.pack(">H", 1)
                            )
                            continue
                        if declared > 16 * 1024 * 1024:
                            send_ipc_frame(
                                stream, 0x8005, request_id, struct.pack(">H", 7)
                            )
                            continue
                        contents = bytearray()
                        expected_index = 0
                        while len(contents) < declared:
                            chunk_operation, chunk_request, chunk_payload = read_ipc_frame(stream)
                            if (
                                chunk_operation != 6
                                or chunk_request != request_id
                                or len(chunk_payload) <= 4
                                or struct.unpack(">I", chunk_payload[:4])[0] != expected_index
                            ):
                                raise ValueError("invalid clipboard write chunk")
                            contents.extend(chunk_payload[4:])
                            expected_index += 1
                            if len(contents) > declared:
                                raise ValueError("clipboard write exceeded declared length")
                        if len(contents) != declared:
                            raise ValueError("clipboard write length mismatch")
                        status = 6 if self.fail_writes else 0
                        if status == 0:
                            self._publish(bytes(contents))
                        send_ipc_frame(
                            stream, 0x8005, request_id, struct.pack(">H", status)
                        )
                    elif operation == 8:
                        if len(payload) != 64 or payload[:32] != token:
                            send_ipc_frame(
                                stream, 0x8008, request_id, struct.pack(">H", 3)
                            )
                            continue
                        self._restore(payload[32:])
                        send_ipc_frame(
                            stream, 0x8008, request_id, struct.pack(">H", 0)
                        )
                    elif operation == 2:
                        send_ipc_frame(stream, 0x8002, request_id, struct.pack(">H", 0))
                        return
                    elif operation == 3:
                        send_ipc_frame(stream, 0x8003, request_id, struct.pack(">H", 0))
                    else:
                        send_ipc_frame(
                            stream, operation | 0x8000, request_id, struct.pack(">H", 4)
                        )
        except (EOFError, OSError, ValueError):
            return

    def stop(self):
        self.stopping.set()
        self.listener.close()
        self.thread.join(timeout=2)
        # Like a real service exit: every session sees its connection close.
        with self.lock:
            connections = list(self.connections)
            self.connections.clear()
        for stream in connections:
            try:
                stream.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            stream.close()
        try:
            self.path.unlink()
        except FileNotFoundError:
            pass
