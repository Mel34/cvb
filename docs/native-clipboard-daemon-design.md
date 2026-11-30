# CVB Shared Native Clipboard Service — Design

**Status:** Proposed architecture, approved for implementation planning  
**Repository:** `Mel34/cvb`  
**Implementation branch:** `feat/native-wayland-clipboard`  
**Scope:** Replace per-session `wl-copy` / `wl-paste` subprocess use with one shared native Wayland clipboard owner serving multiple CVB sessions.

> **Process ownership clarification:** This document describes the native clipboard subsystem, not a separate daemon process. The subsystem runs inside `cvb-service`, whose lifecycle is defined by [CVB 0.9.0 Shared Master Architecture](cvb-0.9.0-architecture.md). There is no per-client daemon, on-demand daemon launcher, or separate clipboard systemd unit. The service is enabled through `default.target` and remains available without a graphical session. Wayland connectivity is optional and dynamically managed.

## 1. Context and problem

CVB is commonly used in several terminal sessions at once (typically three or four). A clipboard service embedded independently in every CVB process would create multiple Wayland connections and competing data-control sources. Since the Wayland clipboard selection is shared compositor state, each new publication can replace the previous selection. The lifetime of an individual terminal must not determine the lifetime of a clipboard publication.

The native Wayland engine already has working EXT and WLR data-control discovery, text reads, publication, and real-compositor tests. The next architectural step is to separate that engine from terminal-session lifetimes.

## 2. Architecture decision

**Use one service-owned native Wayland clipboard engine, shared by all CVB terminal sessions.**

CVB sessions are IPC clients. They do not create their own data-control devices, own Wayland sources, or directly manage clipboard transfer workers.

The service's clipboard subsystem owns:

- One Wayland connection and event queue.
- One selected data-control protocol (prefer EXT, fall back to WLR).
- The relevant seat and data-control device.
- Current selection/offer state and all source objects it publishes.
- Bounded read-transfer workers and publication lifecycle.
- The local IPC listener and request scheduler.

Each CVB session owns only its local IPC connection and pending requests. Exiting or crashing one client must not terminate the daemon or invalidate a publication.

Conceptual topology:

```text
 CVB session A ─┐
 CVB session B ─┼── Unix-domain socket ── Shared clipboard daemon
 CVB session C ─┤                              │
 CVB session D ─┘                              │ one Wayland connection
                                               ▼
                                      EXT data-control
                                      or WLR data-control
                                               │
                                               ▼
                                          Compositor
```

There is one daemon per compositor session, not one daemon per terminal and not one global daemon across unrelated graphical logins/displays.

## 3. Runtime discovery, connection, and lifetime

### Runtime location

The IPC socket is owned by `cvb-service` and lives beneath `$XDG_RUNTIME_DIR/cvb/service/`. This is distinct from the existing `$XDG_RUNTIME_DIR/cvb/focus/` registry used by CVB clients. The systemd unit creates and manages the service runtime directory.

Never use untrusted raw `WAYLAND_DISPLAY` text directly as a filesystem path.

### Service startup

The service starts independently of Wayland. A missing `WAYLAND_DISPLAY`, unavailable compositor socket, or absent seat must not prevent service startup or session IPC from becoming available.

The service discovers and establishes a Wayland connection when a supported graphical endpoint becomes available. It monitors connection loss and supports reconnection without restarting the service or its CVB clients. Only the service creates Wayland data-control devices and sources.

There is one service process per user manager. The initial implementation supports one active Wayland clipboard endpoint at a time. Multiple simultaneous endpoints require a separate design.

### Lifetime

The service outlives every individual CVB session and any clipboard publication it owns. It remains alive across graphical-session transitions and does not exit when the last client disconnects.

Service shutdown releases its Wayland objects and therefore relinquishes a CVB-owned selection. This is expected and must be explicit; the service must not claim clipboard persistence across its own death.

## 4. IPC transport and protocol

Use a Unix domain stream socket. Treat the socket as a local privileged interface, not as a public network service.

### Security

- Restrict the runtime directory and socket permissions.
- Where supported, validate peer credentials (UID, and PID for diagnostics) using the platform's Unix peer-credential mechanism.
- Accept only the current user.
- Bound concurrent client connections, queued requests, frame sizes, and per-client outstanding requests.
- Never interpret clipboard payloads as commands or paths.
- Do not log clipboard contents.
- Close malformed or over-limit clients without affecting other clients.

### Framing

Use an explicit versioned, length-delimited message format. Do not rely on newline-delimited payloads because clipboard text can contain arbitrary newlines and NUL bytes. Include a request ID so replies can be correlated when clients issue concurrent requests.

Every request receives exactly one terminal response (success or structured error), except when the client disconnects. The protocol must define maximum frame and payload sizes and reject oversized lengths before allocating memory.

### Initial operations

| Operation | Meaning |
|---|---|
| `PING` | Health check and protocol version |
| `STATUS` | Selected Wayland protocol, seat/device state, selection kind/generation, daemon health |
| `READ_TEXT` | Read the current selection as supported text, preserving exact bytes |
| `WRITE_TEXT` | Publish supplied text as the current selection |
| `CLEAR` | Relinquish the selection only if the current selection is still owned by this daemon |
| `SHUTDOWN` | Administrative operation; not exposed to ordinary CVB sessions |

The initial API is text-focused. MIME negotiation should preserve the existing supported text aliases and deterministic preference order. Binary clipboard formats are out of scope until separately designed.

## 5. Concurrency and selection semantics

### Reads

Multiple clients may read concurrently, subject to a global bounded reader limit and per-client limits. Each read must have a deadline and cancellation path. A disconnected client must not leave an unbounded worker or retained pipe behind.

Reads observe the selection current at the operation's defined linearization point. If the selection changes during a read, the implementation must either complete from the offer it already captured or return a defined selection-changed error; it must not mix bytes from different offers.

### Writes

All publication requests are serialized by the daemon's single owner/event loop. Each accepted write receives a monotonically increasing generation. The last successfully processed write becomes the current CVB publication. A failed write must not be reported as successful or overwrite the last known good service state.

When two sessions write concurrently, queue order determines the winner. The response must make clear whether the requested generation was actually published. Do not promise ordering based on wall-clock timestamps.

### External applications

External Wayland clients remain free to replace the clipboard. The daemon must observe selection changes, update its state, and release obsolete source/offer resources. External replacement does not terminate the daemon.

After an external application replaces a CVB publication, a later `CLEAR` from a CVB session must not clear the external selection. The daemon must compare ownership/generation against the currently active selection before clearing.

### Session lifecycle

- A CVB client exit does not affect daemon or clipboard ownership.
- A client crash closes only its IPC connection and cancels its pending work.
- A daemon crash loses its Wayland ownership; clients detect IPC failure and may restart/reconnect the daemon.
- Restart must not claim that the previous clipboard is still owned by CVB.
- Concurrent daemon startup must resolve to one owner, never two.

## 6. State and privacy

Clipboard data remains in memory only. Do not add disk persistence, automatic history, swap-backed application caches, or content logging as part of this work.

The daemon stores only the current state needed to service Wayland selection requests and active transfers. Apply payload limits consistently to both IPC and Wayland transfers. The existing 16 MiB native transfer limit is the initial ceiling; changing it requires tests and a design update.

## 7. Failure handling and observability

Define structured error categories for at least:

- daemon unavailable / startup timeout;
- unsupported protocol or missing seat;
- no text selection;
- unsupported MIME type;
- payload too large;
- transfer timeout or I/O failure;
- request queue full;
- reader/client limit reached;
- selection changed during operation;
- compositor connection lost;
- malformed IPC frame / protocol version mismatch.

Diagnostics may include request ID, operation, generation, selected protocol, byte count, and error category. They must not include clipboard contents.

A compositor disconnect transitions the daemon to a failed state, closes or rejects outstanding operations, and notifies clients. Reconnection policy should be explicit; do not continue serving stale ownership state.

## 8. Implementation plan

### Phase A — stabilize the Wayland engine

- Keep the existing EXT/WLR native engine and real-compositor tests.
- Make selection/source identity and ownership transitions explicit.
- Verify old source cleanup, offer cleanup, reader cancellation, and bounded shutdown.
- Add tests for sequential reads and writes on one service instance.

### Phase B — extract the daemon owner

- Move Wayland connection, event loop, and source lifecycle into a daemon-owned component.
- Add runtime-directory, socket, lock, and single-instance handling.
- Ensure daemon startup is independent of a CVB terminal's lifetime.

### Phase C — implement IPC

- Add versioned length-delimited framing and request IDs.
- Implement bounded concurrent clients and serialized writes.
- Add peer-credential checks, limits, structured errors, and disconnect cancellation.
- Add a small IPC client library for CVB.

### Phase D — multi-session validation

Test at least four simultaneous clients, including:

- concurrent reads;
- concurrent writes with deterministic winner/generation;
- one client exiting after publishing;
- one client crashing during a read;
- external application replacing the selection;
- a later client reading that external selection;
- daemon crash and restart;
- two clients racing to start the daemon;
- malformed and oversized IPC frames;
- reader, queue, and connection limits.

### Phase E — CVB integration and retirement of subprocesses

- Route existing clipboard reads and writes through the IPC client.
- Preserve existing deferred clipboard/recovery behavior and command-block semantics.
- Keep a controlled fallback during development if required, but never run a second independent native owner.
- Remove `wl-copy` / `wl-paste` dependencies only after regression and real-session testing passes.

## 9. Acceptance criteria

The architecture is ready for production integration when:

1. Four CVB sessions share one daemon and one Wayland data-control owner.
2. A publication remains available after its originating CVB session exits.
3. Concurrent reads are safe and bounded.
4. Concurrent writes are serialized and have deterministic, observable outcomes.
5. External clipboard ownership changes are detected and respected.
6. A stale CVB clear request cannot erase an external application's selection.
7. Client failure does not affect other clients.
8. Daemon failure is detected and reported honestly; restart creates a new owner without stale-state claims.
9. Startup races cannot create multiple daemons for the same compositor.
10. Clipboard contents are not persisted or logged.
11. Existing CVB clipboard and deferred-recovery tests continue to pass.

## 10. Explicit non-goals

- Clipboard history or persistence.
- Cross-device clipboard synchronization.
- Binary/image/file clipboard support in the first IPC version.
- One daemon shared across different Wayland compositor sessions.
- Allowing each CVB terminal to publish directly through its own Wayland connection.
- Claiming clipboard ownership survives compositor or daemon termination.

---

**Decision summary:** CVB terminal processes are clients, not clipboard owners. A single per-compositor daemon owns the Wayland connection and selection lifecycle; local IPC coordinates all sessions. This is the required architecture for reliable multi-terminal CVB use.
