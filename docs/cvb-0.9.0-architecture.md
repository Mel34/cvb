# CVB 0.9.0 — Shared Master Architecture

**Status:** Architecture decision for CVB 0.9.0  
**Repository:** `Mel34/cvb`  
**Current implementation branch:** `feat/native-wayland-clipboard`  
**Related subsystem design:** [Native Clipboard Daemon Design](native-clipboard-daemon-design.md)

## 1. Purpose

CVB is commonly used in several terminal sessions at once. Each resident client already performs substantial work correctly: it owns its PTY and shell, captures command output, tracks terminal focus, delays automatic clipboard writes until focus conditions are satisfied, protects useful command blocks from unhelpful overwrites, and implements clipboard recovery behavior.

CVB 0.9.0 must not move those responsibilities into a central process or reimplement them. The purpose of the master is narrower: provide the shared infrastructure that individual clients cannot safely own independently.

**Architecture decision:** introduce one CVB background service, supervised by `systemd --user` as `cvb.service`. Its user-facing executable is `cvb-service`. It owns shared session coordination and, when available, the native Wayland clipboard connection. It provides session registration, identity, and serialized clipboard IPC to multiple CVB clients.

Clients remain intelligent, independent terminal processes. The master coordinates shared resources; clients continue to execute and make client-local behavioral decisions.

## 2. Goals

1. Provide one native Wayland clipboard owner for all CVB sessions in a graphical Wayland session.
2. Allow multiple CVB clients (typically three or four) to use the clipboard concurrently and predictably.
3. Issue each connected CVB client a unique, ephemeral session identity token.
4. Attribute clipboard requests to the originating session.
5. Serialize clipboard publications through one authority.
6. Keep the master independent of individual terminal lifetimes.
7. Preserve all working client-side focus, capture, usefulness, deferral, and recovery behavior.
8. Establish a small, versioned local IPC boundary that can support future shared CVB infrastructure without prematurely creating a generic service bus.

## 3. Non-goals and responsibilities that remain client-side

The master is not a replacement for the CVB client and is not a shell supervisor.

The following remain in the existing client processes:

- PTY creation, ownership, resizing, terminal I/O, and child Bash lifecycle.
- Bash integration, command-boundary detection, command execution, and output capture.
- Focus detection and focus-related eligibility decisions.
- Global-hotkey observation and the existing client-side selection behavior unless a separately justified future change is approved.
- Deciding whether captured output is useful enough to publish.
- Delaying automatic writes until the existing focus conditions are met.
- Protecting useful command blocks from being overwritten by less useful content.
- Deferred clipboard recovery, snapshots, and client-local recovery state.
- File, directory, screen, and command capture logic.
- Any decision about what a command means or whether it succeeded.

The master must not independently second-guess these policies. A client submits a publication request only after its existing policy decides that a write should occur. The master provides shared ownership, attribution, serialization, and transport.

No transcript registry, global focus arbiter, global hotkey listener, cross-session command scheduler, or general message bus is included in this reduced 0.9.0 scope. Such features require separate demonstrated needs and design decisions.

## 4. Process model and lifecycle

### 4.1 One desktop-independent systemd user service

The service runs as a user service, without root privileges:

- Unit name: `cvb.service`.
- Executable: `cvb-service`.
- Supervision: `systemd --user`.
- Activation target: `default.target`.
- Installation and enablement are explicitly user-controlled:
  `systemctl --user enable --now cvb.service`.
- The service is independent of RediWM, GNOME, KDE Plasma, or any other desktop environment.
- The service starts with the systemd user manager and remains alive independently of terminal clients and graphical-session transitions.
- Exiting the last CVB client does not stop the service or discard a clipboard selection.
- systemd restarts the service after an unexpected failure.
- An explicit administrative stop or user-manager shutdown releases service-owned resources and clipboard ownership.

The service must not require a graphical session to start. It must start successfully in a TTY, SSH session, or headless environment. Wayland clipboard connectivity is an optional, dynamically available subsystem, not a prerequisite for service startup.

When a supported Wayland session becomes available, the service may establish its clipboard connection. When that compositor disappears, the clipboard subsystem reports disconnection and releases invalid state without terminating the service. Reconnection must be supported without restarting CVB clients or requiring a desktop-specific lifecycle hook.

The service does not start, stop, or depend on `graphical-session.target`. It does not require RediWM changes or desktop-specific autostart integration.

There is one service process per systemd user manager. The initial clipboard implementation supports one active Wayland clipboard endpoint at a time. Multiple simultaneous compositor endpoints under one user manager require an explicit future design rather than implicit selection of an arbitrary display.

### 4.2 Runtime files and single-instance guarantee

Use a private service runtime directory at `$XDG_RUNTIME_DIR/cvb/service/`, normally mode `0700`, and a Unix socket normally mode `0600`. The systemd unit owns this directory through `RuntimeDirectory=cvb/service`.

This path is deliberately separate from `$XDG_RUNTIME_DIR/cvb/focus/`, which is already used by existing CVB clients. Service startup, shutdown, and systemd runtime-directory cleanup must never remove or interfere with the existing focus registry.

Never place clipboard contents, session tokens, or persistent session state on disk.

There must be exactly one service instance per user manager. Startup and stale-socket handling must be race-safe. Do not unlink a socket while a live service owns it. If multiple Wayland displays are supported in a future version, derive safe endpoint identities rather than using untrusted environment text directly as paths.

## 5. Master responsibilities

The master has only these initial responsibilities:

1. **Session authority:** accept client registrations, issue session identities, track live IPC connections, and invalidate disconnected sessions.
2. **Clipboard authority:** own the single Wayland connection, data-control device, selection state, source objects, and transfer lifecycle.
3. **Clipboard request coordination:** validate that a request belongs to a registered session, apply bounded admission, serialize writes, and correlate replies.
4. **Health and diagnostics:** expose service/protocol state and structured errors without exposing clipboard contents. Lack of a graphical session is a valid service state, not a fatal error.

The master should be internally modular. Session management, IPC framing, clipboard arbitration, and the Wayland engine should be separately testable components. This is not a requirement to split them into multiple processes.

## 6. Session registration and identity tokens

### 6.1 Registration

A client connects to the master socket and sends a versioned `REGISTER` request containing only the protocol/client metadata required for compatibility and diagnostics. The master obtains local peer credentials from the Unix socket where supported (at minimum UID; PID for diagnostics and lifecycle checks).

The master accepts only clients belonging to the same user. On successful registration it returns:

- a newly generated session ID (non-secret diagnostic identifier);
- a cryptographically random, unpredictable session token;
- negotiated IPC protocol version and service capabilities.

Tokens are generated from the operating system cryptographic random source, are in-memory only, and are never logged or persisted. A token is bound to the registering IPC connection; it is not a reusable cross-machine credential and is not accepted from a different connection.

### 6.2 Token semantics

A session token identifies and authenticates one registered CVB session to the master. It supports attribution, request isolation, and revocation. It does not itself grant unrestricted authority to bypass client-side clipboard policy.

The master invalidates the token when the connection closes, the client is explicitly unregistered, or the master shuts down. A master restart creates a new authority epoch: all prior tokens are invalid and clients must reconnect and register again. Tokens must never be silently reused.

Session identity and operation authorization are separate concepts. Clipboard writes are accepted only over the registered connection and pass through the master's serialized write admission. If a future operation needs a narrower capability, define a scoped, short-lived capability for that operation rather than broadening the session token.

### 6.3 Liveness

The IPC connection is the primary liveness signal. EOF or socket error immediately marks that session disconnected, cancels its outstanding requests where safe, and invalidates its token. A heartbeat may be added only if a demonstrated transport or lifecycle need requires it; do not add a periodic ping protocol by default when the socket already provides disconnect notification.

The master does not infer terminal focus from connection liveness. Focus remains client-side.

## 7. IPC protocol

Use a local Unix-domain stream socket with explicit versioned, length-delimited framing. Do not use newline-delimited payloads: clipboard text may contain newlines and NUL bytes.

Each request includes a request ID. Each response echoes that ID and contains either a result or a structured error. Validate frame lengths before allocation. Define bounded maximum payload size, connection count, queued requests, and outstanding operations per client.

Initial operations:

| Operation | Purpose |
|---|---|
| `REGISTER` | Establish a session and receive its session ID/token |
| `UNREGISTER` | Explicitly end the session; socket close also ends it |
| `PING` | Optional diagnostic health check; not a required heartbeat |
| `STATUS` | Return service health, protocol selection, session count, and selection metadata |
| `READ_TEXT` | Read the current supported text selection |
| `WRITE_TEXT` | Submit a text publication request from the registered session |
| `CLEAR_OWN_SELECTION` | Clear only a selection still owned by the master and matching the caller's publication identity, if that operation is needed by existing client behavior |

Do not expose an ordinary client `SHUTDOWN` operation. Administrative service control belongs to systemd or a separately permission-checked maintenance interface.

The first IPC version is text-focused and preserves the native engine's deterministic MIME preference and exact-byte behavior. Binary, image, and file clipboard formats are outside this design.

## 8. Clipboard ownership and arbitration

### 8.1 Single Wayland owner

Only the master communicates with the Wayland clipboard. It owns one Wayland connection and one selected data-control protocol (prefer EXT data-control, fall back to WLR data-control when available). No CVB client may independently create a Wayland data-control device or publish a source.

The existing native Wayland implementation is reused and hardened as an internal master subsystem. It is not a second daemon and not a per-client service.

### 8.2 Reads

Any registered session may request a text read. Multiple reads may proceed concurrently within global and per-session limits. Each read has a deadline and cancellation path. A client disconnect cancels its pending read without affecting other clients.

A read is associated with one captured selection/offer generation. If the selection changes during transfer, the implementation must either finish from the captured offer or return a defined selection-changed error; it must never mix content from different offers.

### 8.3 Writes

Clients decide whether content should be published using their existing focus, command usefulness, deferral, and recovery rules. The master does not duplicate those rules.

The master serializes all accepted writes through one publication queue. It assigns monotonically increasing publication generations and returns the outcome to the originating session. Concurrent requests are ordered by admission/queue order, not wall-clock timestamps. A request is not reported successful until the Wayland publication has reached the implementation's defined acknowledgement point.

The original master/slave concept of one exclusive clipboard-write authority is preserved at the service boundary: there is one master-owned publication authority and at most one active publication operation at a time. Clients request a write; they do not receive or retain a transferable global clipboard-owner token. If implementation requires an internal one-operation permit, it remains an internal master capability and is released on completion, cancellation, or failure.

The master must not decide that one session's command block is more useful than another's. That semantic decision already belongs to the clients. The master guarantees deterministic serialization and attribution.

### 8.4 External applications

External Wayland applications remain free to replace the selection. The master observes selection changes, updates ownership metadata, and releases obsolete source/offer resources. External replacement does not terminate the master.

A stale client clear request must never clear an external application's selection or a newer CVB publication. Clear is conditional on the currently active publication identity/generation still matching the request.

The daemon keeps clipboard data in memory only. No history, disk persistence, or content logging is introduced.

## 9. Failure handling and recovery

The master reports structured failures for at least:

- service unavailable or startup timeout;
- unsupported protocol or missing seat;
- no current text selection;
- unsupported MIME type;
- payload too large;
- transfer timeout or I/O failure;
- request queue full or client/reader limit reached;
- selection changed during read;
- compositor connection lost;
- malformed IPC frame or protocol-version mismatch;
- invalid, expired, or connection-mismatched session token.

A client disconnect affects only that client. A master crash or compositor disconnect invalidates all registered sessions and loses any master-owned clipboard selection. Clients detect the lost IPC connection, reconnect after systemd has restarted the master, and register for new tokens. The system must not claim that old clipboard ownership or session identity survived the restart.

Clipboard contents are never included in logs or diagnostic output. Diagnostics may include session ID, request ID, operation, generation, byte count, protocol, and error category.

## 10. Compatibility and migration

The master is introduced without changing the semantics of the existing CVB clients.

Migration sequence:

1. Keep existing client-side clipboard policy and recovery behavior unchanged.
2. Add the master and IPC client behind a controlled feature/configuration boundary.
3. Route native clipboard reads/writes through the master in test builds.
4. Compare behavior against existing tests and real compositor scenarios.
5. Enable the master path for normal sessions only after multi-session tests pass.
6. Remove direct `wl-copy` / `wl-paste` use only after all relevant paths are migrated and regression-tested.

Do not allow a client fallback to start its own competing native clipboard owner while the master is active. If the master is unavailable, fail clearly or use an explicitly designed compatibility path that cannot create split ownership.

## 11. Implementation phases

### Phase 1 — service process and systemd lifecycle

- Add the `cvb-service` executable.
- Implement startup, shutdown, signal handling, structured logging, and health status.
- Add and test the `cvb.service` systemd user unit.
- Enable activation through `default.target`.
- Verify operation without Wayland, including TTY, SSH, and headless startup.
- Establish the private `$XDG_RUNTIME_DIR/cvb/service/` directory without disturbing the existing focus registry.
- Verify service persistence across graphical-session transitions.
- No clipboard integration changes to existing clients yet.

### Phase 2 — session registry and tokens

- Implement Unix socket accept loop and peer credential validation.
- Implement versioned framing and request IDs.
- Add `REGISTER` / `UNREGISTER`, random session tokens, connection binding, revocation, and restart invalidation.
- Test multiple simultaneous clients and client crash/disconnect.

### Phase 3 — native clipboard subsystem integration

- Move the existing Wayland engine under master ownership.
- Ensure one Wayland connection/data-control device per compositor session.
- Add session-attributed read/write IPC.
- Serialize publication operations and bound concurrent reads.
- Verify external replacement and stale-clear protection.

### Phase 4 — multi-session and failure testing

Test at least four simultaneous clients:

- all register and receive distinct tokens;
- simultaneous reads;
- simultaneous writes and deterministic generation ordering;
- originating client exits after publication;
- one client crashes during a read;
- external application replaces the selection;
- a later client reads the external selection;
- stale clear cannot erase an external or newer CVB selection;
- master crash/restart invalidates old tokens and clients re-register;
- concurrent startup cannot create two masters;
- malformed and oversized IPC frames are rejected;
- connection, reader, and request-queue limits are enforced.

### Phase 5 — client integration

- Add a small client IPC module to CVB.
- Preserve existing focus gating, usefulness decisions, deferred writes, snapshots, and recovery logic.
- Replace direct clipboard subprocess calls incrementally.
- Run the existing full test suite and focused multi-session integration tests.
- Remove obsolete external clipboard dependencies only after parity is demonstrated.

## 12. Acceptance criteria

CVB 0.9.0's shared-master foundation is complete when:

1. `cvb-service` runs as a supervised `systemd --user` service through `default.target`, independently of graphical-session state.
2. Four or more CVB clients can register concurrently and receive distinct ephemeral tokens.
3. Client disconnect invalidates only that client's identity and pending work.
4. A client can exit after publishing without destroying the clipboard selection.
5. All CVB clipboard operations pass through one master-owned Wayland connection.
6. Reads are concurrent, bounded, and associated with a stable selection generation.
7. Writes are serialized, attributed, and have deterministic outcomes.
8. External applications can replace the clipboard without terminating the master.
9. Stale clear requests cannot erase external or newer selections.
10. Master restart invalidates old tokens and clients can re-register.
11. Existing client-side focus, usefulness, command-block protection, deferred clipboard, and recovery behavior remains unchanged.
12. Clipboard data and session tokens are not persisted or logged.

## 13. Summary of decisions

- **One service:** `cvb.service`, supervised by `systemd --user`, independent of desktop environments, graphical-session lifetimes, and terminal lifetimes.
- **Many clients:** each CVB terminal retains its PTY, shell, capture, focus, and clipboard policy.
- **Session tokens:** issued by the master, ephemeral, connection-bound, and revoked on disconnect.
- **One clipboard authority:** only the master talks to Wayland; clients submit attributed requests.
- **Client intelligence stays local:** focus gating, useful-content decisions, deferred writes, and recovery are not moved into the master.
- **Small initial scope:** no transcript registry, global focus arbiter, global hotkey migration, or generic message bus in this phase.
- **No persistence:** clipboard contents and session tokens remain in memory only.

The guiding rule for CVB 0.9.0 is:

**The master coordinates shared infrastructure. The clients retain their existing intelligence and execute their own work.**
