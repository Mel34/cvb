# Persistent Native Wayland Clipboard Service

Status: implementation plan  
Branch: `feat/persistent-native-clipboard-service`  
Starting point: `d0762c9` (`feat/native-wayland-clipboard`)

## Goal

Replace CVB's per-operation `wl-paste` and `wl-copy` subprocesses with one reusable native Wayland data-control service. The service must preserve the existing clipboard recovery semantics and exact payload bytes while keeping Wayland protocol objects confined to one owner thread.

The current `clipboard_probe` implementation is the protocol reference and remains an isolated diagnostic until the service passes live compositor tests.

## Process and thread ownership

1. The service owns exactly one `wayland_client::Connection`, event queue, registry, selected data-control manager, seat, and data device.
2. All Wayland proxies and protocol calls remain on the service thread. Callers never receive a Wayland proxy.
3. The service starts in the PTY **parent**, after `forkpty` has returned. Starting a thread before `forkpty` would leave the child with an unsafe post-fork multithreaded runtime.
4. Standalone CVB commands that do not create a PTY may start the service lazily.
5. The service exposes a small synchronous API to callers. Internally it uses a bounded command queue, a wake descriptor, and per-request replies. Queue saturation and request deadlines return explicit errors; callers must not wait indefinitely.
6. Shutdown is explicit: stop accepting requests, destroy the active source/device/manager on the owner thread, flush best-effort, and join the thread.

## Protocol discovery

- Preserve the tested preference: `ext_data_control_manager_v1` first, then `zwlr_data_control_manager_v1`.
- Explicit protocol selection remains useful for diagnostics and integration tests.
- Bind exactly one `wl_seat` for the first implementation. If zero or multiple seats are advertised, return a clear error rather than silently selecting an arbitrary seat.
- Complete registry discovery and initial selection synchronization before reporting successful startup.
- Do not silently fall back to `wl-copy`/`wl-paste` after native startup or transfer failures. That would conceal lifecycle defects and make behavior environment-dependent.

## Service API

The first production API is intentionally narrow:

- `start(preference) -> Service`: start the owner thread and wait for a startup result.
- `read_text() -> Result<Vec<u8>, Error>`: read the current text selection, preserving all bytes including trailing newlines and distinguishing an empty offer from no supported text offer.
- `write_text(bytes) -> Result<(), Error>`: validate UTF-8 and the 16 MiB bound, then publish the exact bytes.
- `shutdown() -> Result<(), Error>`: stop and join the service.

The service is synchronous at its public boundary to fit CVB's existing recovery workflow. The request channel is bounded (initial capacity 16); each request has a finite deadline. A full queue returns a busy error rather than blocking the PTY proxy.

## Event loop and wakeups

Use a Linux `eventfd` to wake the owner thread when a request is queued. Poll the eventfd and Wayland connection together. The owner loop:

1. dispatches pending Wayland events;
2. drains queued commands;
3. flushes outgoing Wayland requests;
4. prepares a Wayland read and polls the connection plus eventfd;
5. reads Wayland events only when the connection is readable.

This avoids a periodic polling sleep and keeps selection cancellation responsive. Handle `EINTR`, `WouldBlock`, disconnects, and poll error flags explicitly.

## Selection and publication lifecycle

- Track the latest selection event and its offered MIME types. Selection changes invalidate stale offer metadata.
- Keep active data sources and their immutable payloads alive until the compositor sends `cancelled` or the service shuts down.
- A source's `send` event must be answered independently so concurrent paste requests do not block the Wayland event loop.
- Keep the existing bounded writer policy: at most 8 concurrent writers per publication, nonblocking writes, and a 2-second writer deadline.
- A cancelled source is retired without destroying a newer source. Source identity must be checked by Wayland object ID.
- Do not join potentially stalled writer threads from inside a Wayland event callback. Their bounded timeout and owned descriptors must let them finish independently.

## Clipboard recovery integration

Keep `RecoveryState` semantics unchanged:

- snapshot the current clipboard before publishing;
- remember displaced content only when the previous selection was not already CVB's own;
- update the published association only after a successful native publication;
- restore displaced content only while the current selection still matches CVB's publication;
- retain displaced content after transient read failures;
- preserve exact bytes, including empty offers and trailing whitespace.

Replace the subprocess implementations behind the existing snapshot/write boundary only after the standalone service is proven. Preserve test seams by injecting read/write operations into `RecoveryState` tests.

## Rollout stages

### Stage 1 — service core, isolated from production

- Add a reusable service module beside the current protocol implementation.
- Reuse the tested protocol selection, MIME handling, bounded transfer, and publication code where practical.
- Implement owner-thread startup, bounded requests, wakeup, read/write, cancellation, and shutdown.
- Add deterministic unit tests for queue behavior, request deadlines, selection state, source replacement, writer bounds, and shutdown.
- Keep `clipboard.rs` on its existing subprocess backend.

### Stage 2 — recovery integration

- Start the service after `forkpty` in the parent and shut it down after the proxy exits.
- Add lazy startup for standalone CVB commands.
- Route snapshot and publication through the service.
- Keep the recovery state machine and user-visible behavior unchanged.
- Do not add an automatic subprocess fallback.

### Stage 3 — live validation and default enablement

- Run repeated read/write operations on both EXT and WLR.
- Verify Unicode, empty payloads, trailing newlines, large payloads, concurrent paste requests, external owner replacement, cancellation, and shutdown.
- Verify the service survives many successive clipboard operations without reconnecting.
- Run `cargo fmt`, focused native tests, `cargo test --locked`, `cargo build --locked --bin cvb`, and `git diff --check`.
- Remove the old subprocess backend only after native production integration passes.

## Non-goals for this change

- Multiple-seat selection UI.
- Non-text clipboard formats, URI lists, images, or rich text.
- Clipboard history or persistence across compositor restarts.
- A background daemon shared across independent CVB processes.
- Changing command-block capture, deferred clipboard overwrite protection, chunking, or repaste semantics.

## Acceptance criteria

The native service is the single clipboard transport for a CVB process; no per-operation clipboard subprocess is spawned. All Wayland objects are confined to the owner thread. Requests are bounded and fail explicitly on saturation, timeout, or disconnection. Clipboard bytes and recovery semantics remain unchanged. Both supported data-control protocols pass live lifecycle tests.
