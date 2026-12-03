# Native Wayland clipboard — design plan

> Historical design draft. The implementation and current decisions are tracked in [the CVB 0.9.0 integration plan](plans/cvb-0.9.0-integration-plan.md); this document's proposed per-process fallback and no-systemd assumptions were superseded by the shared `cvb-service` architecture.

Status: proposed; implementation not started.
Baseline: v0.8.4 (f570e93); 687 unit tests and 78 PTY checks passed before the version bump. Real Wayland acceptance remains pending.
Branch: feat/native-wayland-clipboard.

## Goal

Replace external wl-copy/wl-paste invocations with native Rust clipboard transport while preserving CVB's terminal capture, file/directory bridging, patch review, repaste, focus arbitration and chunk pager behavior. Improve ownership tracking and bounded I/O; do not turn CVB into a general clipboard manager.

## Audit findings

- src/clipboard.rs centralizes snapshot_clipboard, write_clipboard, copy_to_clipboard, RecoveryState, LAST_COPY and chunking. Existing callback injection provides a migration seam.
- snapshot_clipboard_with uses a 16 MiB bound and 750 ms deadline; write_clipboard writes and waits synchronously without a comparable deadline.
- RecoveryState::publish ignores snapshot errors via .ok(), compares payload bytes to infer ownership and holds the global recovery mutex during I/O. Identical external text can be mistaken for an owned offer. Snapshot and replacement are not atomic.
- restore_displaced_if_ours checks bytes again before restoring; transient read failures retain the displaced offer. The report guard suppresses matching pastes independently of restoration success.
- src/pty.rs retains deferred captures and retries delivery on focus; delivery errors must not terminate the session. The chunk pager can block waiting for keys, so clipboard serving cannot depend on the PTY loop.
- scripts/test-pty-capture.py uses fake wl-copy/wl-paste programs. Preserve this coverage via an explicit legacy backend selector and add native tests.
- README.md lists wl-clipboard as a runtime dependency; its focus-loss description also needs reconciliation with actual deferred behavior.

## Architecture

Introduce a transport interface with typed snapshot, publication and ownership results. Keep report formatting, chunk navigation, focus policy, LAST_COPY, paste recognition and displaced-command policy outside the transport. Use owned byte buffers; never trim or silently decode clipboard bytes. Distinguish no selection, empty text, unsupported MIME, timeout, too large, disconnected and permission/protocol failure.

Preferred end state: an on-demand clipboard service implemented as an internal CVB binary mode, shared by clients on the same user/display. It owns a persistent Wayland connection and serves data independently of the terminal and chunk pager. A private Unix socket carries bounded requests and replies. No mandatory systemd service, separate installed executable or compositor-specific private API. Evaluate a simpler per-publication native owner helper first if it meets lifecycle and ownership requirements; justify service complexity before committing to it.

Use a worker/event loop for Wayland and nonblocking pipe transfers. Keep PTY responsiveness bounded; do not hold recovery locks across unbounded I/O. Serve repeated and concurrent paste requests, handle partial writes, EPIPE, cancellation, disconnect and backpressure. Release old offers and buffers on ownership loss; do not continuously download external clipboard contents.

## Protocol investigation gate

Before selecting dependencies, inspect RediWM's actual wlroots data-control globals and supported versions, including ext-data-control-v1 and zwlr-data-control-v1. Verify ordinary clipboard versus primary selection, seat enumeration and selection events. Audit wl-clipboard-rs for protocol coverage, owner lifetime, threading, deadlines, dependencies and ability to expose ownership events. Compare with wayland-client plus generated protocol bindings. Standard wl_data_device alone generally requires focus/serial and is not a sufficient universal background clipboard solution. No protocol support is assumed until verified. Select backend and dependency versions in a recorded design decision; preserve Cargo.lock and avoid unrelated dependency upgrades.

## Ownership and recovery

Represent each observed selection by a display/seat-scoped generation and distinguish a locally published source from external offers using protocol state where possible. A successful publish returns an ownership token; never infer ownership solely from identical bytes. Keep recovery associations session-local and bind each displaced snapshot to the specific publication. Suppress old report pastes without restoring a newer report's displaced data. Preserve exact bytes and trailing whitespace. No automatic execution of recovered commands: only a second explicit paste executes them.

For deferred publications, fail closed when a potentially valuable selection cannot be read or preserved; keep the report pending and provide a clear retry path. No selection and empty text are valid distinct states. Non-text selections and unsupported MIME representations must not be silently destroyed by automatic recovery-oriented publication. Explicit user-requested copy behavior should be documented separately. Initial scope is text; full arbitrary MIME preservation is not promised.

Check generation before replacement/restoration, serialize service-side transactions, invalidate stale tokens on external changes, and acknowledge that Wayland does not guarantee atomic compare-and-swap against external clients. Report restoration success/failure accurately. Do not retry ambiguous publication failures blindly via another backend.

## Lifecycle and isolation

One-shot commands must leave pasteable data after exit. A native owner must remain alive until replaced or compositor disconnects, unless verified compositor persistence makes that unnecessary. A shared service should exit when idle, no clients remain and it owns no selection; it must not clear another application's clipboard on shutdown.

If a service is selected, scope sockets to the actual Wayland display and user under XDG_RUNTIME_DIR, with private directory permissions, peer credential checks, bounded framed messages, request deadlines, race-safe startup and stale-socket recovery. Handle multiple seats explicitly; never select an arbitrary seat silently when ambiguous. Do not log or persist clipboard payloads, create clipboard history, expose network endpoints or execute clipboard content. Bound memory, client count and outstanding transfers. Avoid inheriting terminal descriptors in the owner process.

## Compatibility and migration

Initially retain the subprocess backend as an explicit fallback and test backend. Select native only after capability negotiation; fallback before a mutation, not after an ambiguous write. Preserve current behavior on unsupported compositors and report actionable errors when neither backend works. Do not add SSH/X11 support as part of this feature. Keep existing CLI and config behavior unless a documented backend selector is required.

## Phases and acceptance gates

1. Baseline and protocol spike: verify actual compositor support, inspect crate sources, document dependency/lifetime decision. No production behavior change.
2. Transport abstraction: isolate subprocess transport, introduce typed outcomes and deterministic fake backend. All existing tests pass; no native default yet.
3. Native transport: implement discovery, seat selection, snapshot, publish, source cancellation and bounded asynchronous transfers. Test with real compositor and independent clipboard clients.
4. Lifetime: prove clipboard remains readable after one-shot exit, pager blocking and resident exit; if using shared service, test startup races, multiple sessions, isolation and shutdown.
5. Recovery: integrate generation/token tracking and safe deferred publication; test external changes, identical bytes, stale report replay, failed snapshots and restore failures. Preserve explicit second-paste semantics.
6. Rollout: run full regression and real RediWM acceptance; make native default only after parity. Remove wl-clipboard dependency in a separate reviewed change once supported environments and packaging are verified.

Commit and push each reviewed phase separately. Keep master and v0.8.4 untouched. No release tag or merge until manual acceptance. Keep unrelated changes out.

## Validation matrix

- cargo fmt --check; git diff --check; cargo test --locked; cargo build --locked; cargo build --release --locked; python3 scripts/test-pty-capture.py.
- Preserve baseline 687 unit tests and 78 PTY checks (counts may increase); add native transport tests rather than replacing legacy coverage.
- Exact text bytes, Unicode, trailing newlines, empty/no selection, MIME aliases, non-text offers, 16 MiB limit, stalled source/consumer, cancellation and compositor restart.
- Repeated paste, concurrent readers, external ownership replacement, same bytes from different owner, stale generations, failed publication, multiple CVB sessions and display/seat isolation.
- One-shot file/directory bridge, launch manual, repaste, screen capture, patch review, chunk navigation, focus-out/deferred capture and original clipboard recovery scenario.
- Verify no PTY freeze during stalled transfers, no orphan owner after selection loss, no leaked file descriptors or unbounded memory. Measure latency and resource use against baseline; record results before setting performance thresholds.
- Manual RediWM test: copy a command while CVB is unfocused, return to trigger deferred report, paste report (suppressed), verify displaced command restored, paste explicitly (executes once). Repeat with a newer external clipboard selection and multiple terminals.

## Open decisions

Protocol and library selection; owner helper versus shared service; exact backend selector; timeout and resource budgets beyond baseline snapshot limits; handling multi-seat environments and unsupported MIME. Resolve through the investigation phase rather than guessing. This document is a plan, not a claim of implemented native support.
