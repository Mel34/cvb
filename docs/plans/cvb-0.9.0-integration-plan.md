# CVB 0.9.0 Integration Plan

Status: RELEASED — CVB 0.9.0 (tag v0.9.0), 2026-12-03. All phases complete; live-validated on the user's Arch/Wayland machine (rediwm, rediwm-terminal).

## 2026-12-03 — release

Live validation after the Phase 4 entry below, all on the user's machine in rediwm-terminal:
- Command blocks: original sudo block, `sudo -n`, `read` in a block, Ctrl+C during a command and inside a loop, state/heredoc/function block: all as specified.
- Ctrl+C at an empty prompt: works; notes printed a literal `\u{d}` (fixed in `0bc8e82`, notes are plain text). Republished screenshots (fixed in `597e337`: hotkey captures are not the saved output).
- Outage: note shown; reconnect backoff capped at 2 s, a changed cause reported again, the stale shell "ready" line removed (`d5a39b4`).
- Concurrent terminals: focus-gated publication confirmed.
- Own-report recovery: failed at first because rediwm-terminal (libvterm) turns LF into CR and drops control bytes on paste; matching now compares paste forms (`ba0e231`). Retested: basic recovery, quick second paste (gets the restored text, as it should), cross-terminal recovery and the must-not-restore case all pass.
- Open: an intermittent rediwm-terminal start where the new session accepted no input; not reproducible here with a real compositor (headless sway), the real service and two sessions. Awaiting a `CVB_DEBUG_LOG` from an occurrence.

Packaging: `packaging/arch/PKGBUILD` builds the tag with `--locked`/`--frozen`, runs `cargo test`, depends on libinput, systemd-libs and libcanberra (linked by build.rs), and no longer on wl-clipboard (no code path uses it).

## 2026-12-03 — freeze lifted, 0.8.5 blockers fixed here

Decision (user, 2026-12-03): no 0.8.6 point release. The installed 0.8.4 stays in use; both blockers are fixed on this branch and 0.9.0 is completed from here. `fix/cvb-command-block-dispatch` and `fix/cvb-command-block-paced-dispatch` are superseded and not merged.

Finding: the "0.8.5" package was built from `f0b8219`, which already contained 0.9.0 Phases 1–2 (≈300 commits after `v0.8.4` = `f570e93`). Ordinary output in 0.8.5 reaches the clipboard only through `cvb-service`.

### Bug B — ordinary output no longer reached the clipboard (fixed)

- Confirmed on the user's machine: systemd started `cvb-service` at login, before the compositor exported `WAYLAND_DISPLAY` to the user manager. The service never sees variables imported later, so its owner retried `Could not find wayland compositor` every 8 s forever; every write was rejected as unavailable and the client dropped it without any message.
- Service: when a session registers, the service reads that session's own environment (`/proc/<pid>/environ`, checked against the connection's pidfd so a reused PID is rejected), resolves `WAYLAND_DISPLAY` against its `XDG_RUNTIME_DIR`, and accepts only a socket owned by the service user. The supervisor tries its own inherited environment first and then the most recently supplied session endpoint; a newly supplied endpoint wakes an unavailable supervisor at once instead of waiting out the backoff. An established connection is never replaced. Endpoint policy updated accordingly (the endpoint comes from the environment of a registered, authenticated session of the same user; nothing is scanned or guessed).
- Client: a clipboard outage is shown once on screen, while Bash is reading input, instead of being invisible: either "cvb-service is not running …" (captures wait and are published once it connects) or "output was not copied: cvb-service has no Wayland clipboard connection … `cvb repaste`". A successful publication ends the outage. The no-replay policy for rejected or uncertain writes is unchanged.

### Bug A — pasted command blocks lost commands after sudo (fixed)

- Cause: the whole block was written to the PTY at once; sudo (and any program that flushes or reads terminal input) discarded or consumed the remaining lines.
- New READY marker: `cvb_control_prompt` prints `ESC ] 777;CVB;READY BEL` as its last action, after the user's saved prompt hooks. END still means "command finished"; READY means "the shell is about to read input"; CONT (PS2) already means the shell is reading a continuation.
- `CommandBlockCapture` keeps the lines and writes exactly one line at a time, only when Bash is reading (after READY or CONT). A marker with no line in flight never consumes an unsent line. Ctrl+C (the PTY's VINTR byte) cancels the remaining lines before the interrupt is forwarded; the report lists them as "Not started, cancelled with Ctrl+C". A paste recognized while a block is still running is refused with an on-screen note and never mixed in. Capture accounting and the aggregated report are unchanged.
- Known limit: keystrokes typed while a block command runs and not read by that command reach Bash before the block's next line, as typeahead does in any shell.

### Validation in the development container (2026-12-03, Ubuntu, not the user's Arch machine)

- `cargo fmt --check`, `cargo test --locked` (888 tests: 44 + 756 + 77 + 6 + 5), both release builds, `git diff --check`: passed. Clippy: no new warnings (25 pre-existing).
- `scripts/test-pty-capture.py`: 97 passed, stable over repeated runs. New: terminal-flushing program, program reading stdin, prompt hook that flushes input, 31-command order/exactly-once check, Ctrl+C during a command and at a continuation prompt, recovery after cancel, second paste refused, clipboard outage shown once and again after recovery. The same harness against the unfixed code (`65d4427`) hangs at the first new test: the lines after the flushing program are lost — the sudo defect reproduced without sudo.
- `scripts/test-patch-paste.py` 78, `scripts/test-cli-bridge.py` 11, `scripts/test-command-lifecycle.sh` 35, `scripts/test-completion.sh` 42, `scripts/test-pull-exclude.sh` OK.
- Harness fixes made along the way: the PTY and patch-paste harnesses depended on `CVB_CWD_FILE` from the surrounding CVB session (patch-paste then reported SKIP with exit 0); the fake clipboard service wrote captures non-atomically (readers could see an empty file); a focus test only looked at output before END; `socket_cleanup_preserves_replacement_socket` assumed a new socket never reuses a freed inode (false on ext4). `scripts/test-history.sh` is stale (compiles `src/shell.rs` standalone, not part of `verify.sh`) and was not touched.

### Live validation (user's Arch/Wayland machine, 2026-12-03)

- Candidate service started without `WAYLAND_DISPLAY` (the login condition): it adopted `/run/user/1000/wayland-1` from the first registering session and reached `clipboard_ready`.
- That run exposed a startup race: the first session publishes its startup context immediately after registering, before the supervisor had connected; the write was rejected, startup dropped its session (revoked, re-registered) and the context never reached the clipboard. Fixed in `6a7fd49`: readiness now counts requested and completed connection attempts (service start and each newly supplied endpoint request one); a read, write or restore arriving while an attempt is pending waits for it (at most 5 s) instead of failing. Retested by the user: works.

### Phase 4 — Ctrl+C repaste at an empty primary prompt (implemented)

- Primary prompt = READY seen and nothing started since (CONT, START, END and a dispatched block line clear it).
- Ctrl+C arriving alone at the primary prompt, with no block, pager, review or picker active and a saved buffer present, is held; stdin is not read meanwhile, so later keys keep their order. CVB sends a private key (`ESC [9997~`) bound with `bind -x` (emacs, vi-insert, vi-command) to `cvb_control_ctrl_c_probe`, which reports `READLINE_LINE` emptiness with a `CTRLC;EMPTY` / `CTRLC;LINE` marker. The DEBUG trap ignores the probe.
- Empty: the saved session buffer is republished through the normal dispatch path and a one-line note is shown. Not empty: the held Ctrl+C is forwarded unchanged. Ctrl+C at a continuation prompt, while a command runs, or together with other keys is never held.
- Readline/Bash constraint found in testing: Bash cancels the line only when SIGINT breaks Readline's blocking read. A SIGINT that lands inside the `bind -x` handler, or during the redraw after it, is flagged and acted on later (the line survives and a later command misbehaves). The held Ctrl+C is therefore forwarded only after Readline's redraw, a 10 ms quiet period and with the shell process sleeping (`/proc/<pid>/stat` state `S`); 500 ms bounds every wait. A queued "nudge" key after the interrupt was tried and made it worse (input available means no interrupted read).
- PTY tests: empty prompt copies again (repeatable, announced); typed text is cancelled and does not run; a recalled history line is cancelled; a line emptied with Ctrl+U counts as empty; empty continuation prompt keeps normal Ctrl+C; vi command mode; Ctrl+C together with other keys is ordinary. 113 passed over 10 consecutive runs and 2 runs under full CPU load.

### Next

1. User: live-test Phase 4 in the candidate session (empty prompt, typed text, history recall, vi mode, PS2), plus the remaining blocker checks (original sudo block, `sudo -n`, interactive sudo, Ctrl+C mid-block, outage note, concurrent terminals).
2. Phase 3 live recovery validation (outstanding from before the freeze).
3. Phase 5 — release hardening and packaging (remove `wl-clipboard` from the PKGBUILD; consider `WantedBy=graphical-session.target` where the compositor activates it; README/cvb.1/manual.md for 0.9.0 behaviour).

## Development freeze — 2026-12-02 (lifted 2026-12-03)


- Branch: `feat/cvb-0.9-remove-wl-clipboard`; worktree: `~/Projects/cvb-0.9-remove-wl-clipboard`.
- Code checkpoint: `161cf6117390b51d7dc5a9198e2db07f9f5d7f27` (formatting and visibility cleanup).
- Last tested code: `7a7931b16f9369e5f8505f538cb8911d2e22fc02`. All 864 Rust, 11 CLI bridge, 78 patch-paste and 79 PTY capture tests passed (1,032 total); both release builds and git diff check passed. Formatting failed and a private-interface warning was reported; the cleanup checkpoint addresses these but has not been locally retested.
- Phase 3 implements service-owned displaced clipboard recovery, authenticated asynchronous restoration, selection ownership checks and silent own-report suppression. Automated recovery, repeated-paste and external-takeover regressions passed. Live Wayland recovery validation remains outstanding; data-control does not provide atomic compare-and-set.
- Phase 4 has not started. Installed CVB 0.8.5 remains untouched.
- Blocking defect in 0.8.5: sudo can consume subsequent commands in pasted command blocks because the entire block is submitted to the PTY upfront. A separate development context will implement and validate prompt-driven incremental command dispatch independently.
- Freeze all 0.9.0 development, especially command-block dispatch and related PTY logic. Do not implement the dispatch fix on this branch during the freeze.
- Resume only after the independent fix is validated and ready to integrate. Review overlapping PTY changes, integrate the fix, rerun formatting, full Rust and Python regression suites, both release builds and live Wayland tests, then continue Phase 4.
- Local worktree state after the cleanup commit is not independently verified; the last reported untracked item was a generated Python cache. Do not commit generated caches.


Base: `fix/cvb-repaste-preserves-clipboard` (integrated native service IPC, asynchronous PTY pager and repaste correlation)
Target: CVB 0.9.0

## Release boundary

CVB 0.9.0 replaces all runtime dependence on `wl-copy` and `wl-paste` with one native Wayland clipboard authority owned by `cvb-service`. It also delivers two interaction/recovery improvements:

1. Ctrl+C at an idle, empty **primary** Bash prompt republishes the session's saved CVB buffer. At every other terminal state, Ctrl+C retains normal interrupt/cancel behaviour.
2. If a bracketed paste is identified as CVB's own published output, suppress it and restore the clipboard offer displaced by that publication automatically. Do not print the current warning.

The 0.3 design work is historical and is not a release prerequisite.

## Repository findings

- `feat/native-wayland-clipboard` at `99313c5` is an ancestor of `feat/session-registry`; no cherry-pick is needed.
- `src/wayland_clipboard/` contains the native EXT/WLR data-control implementation and a threaded clipboard owner, currently exposed through the standalone `clipboard_probe`.
- `cvb-service` currently runs only the authenticated session registry. `src/master/mod.rs` does not instantiate the Wayland clipboard owner or route clipboard requests.
- At the integrated repaste base, startup context initialization, explicit file bridging and shutdown-time incomplete-report publication still reached synchronous `wl-copy`/`wl-paste` helpers. This branch migrates those one-shot paths onto authenticated `SessionClient` IPC; process-local displaced-offer recovery remains transitional until Phase 3.
- The master IPC protocol currently supports REGISTER, UNREGISTER and PING, with a 64 KiB frame limit. Clipboard transfer sizing and concurrency must be designed explicitly; simply raising the frame limit without bounded admission would create an avoidable memory-amplification risk.
- The native clipboard `Service::start` currently expects a Wayland connection at startup and reports startup failure if it cannot connect. The production service must instead start and serve session IPC without Wayland, then establish/re-establish the optional clipboard subsystem as a compositor becomes available.
- The existing proxy already has a nonblocking, readiness-driven master IPC client. Clipboard requests must not turn the terminal proxy's poll loop into a blocking request/response path.
- `ReportPasteGuard` already recognizes complete and fragmented CVB report pastes and suppresses them, but currently calls process-local recovery and the proxy prints a warning. This is the integration seam for silent recovery.
- Bash integration emits a primary-prompt END marker and a continuation-prompt CONT marker. A Ctrl+C implementation must distinguish those states and must not mistake an empty continuation line for an empty primary prompt.

## Phase 1 implementation progress

Implemented on `feat/cvb-0.9-native-clipboard-integration`:

- The production `cvb-service` binary now starts the native clipboard supervisor alongside authenticated session IPC.
- The supervisor owns the existing native Wayland clipboard service and prefers EXT data-control with the existing WLR fallback.
- Wayland connection failure is isolated from service startup; IPC remains available while the compositor is absent.
- Clipboard owner thread failure is detected and retried with exponential backoff from 1 to 8 seconds. A successful connection resets the retry delay.
- Service shutdown signals and joins the supervisor; the supervisor shuts down and joins its clipboard owner.
- The standalone `clipboard_probe` remains available for diagnostics.
- Added deterministic tests for retry backoff growth, cap and reset, plus supervisor startup/shutdown.
- Added a deterministic supervisor recovery test: simulate an established clipboard owner disconnecting, verify the supervisor joins the failed owner, retries, starts a replacement owner, and shuts that owner down cleanly. The test uses millisecond retry intervals and does not require a live compositor.
- Endpoint policy (revised 2026-12-03): the single per-user `cvb-service` connects to the Wayland endpoint of its inherited environment (`Connection::connect_to_env`) and, failing that, to the compositor socket named in the environment of the most recently registered CVB session of the same user. It does not scan for or guess compositor endpoints. Supporting multiple simultaneous compositor sessions would still require an explicit future multi-instance design.

Validated manually on the user's Arch/Wayland system:

- With `WAYLAND_DISPLAY` and `WAYLAND_SOCKET` unset, the service reached `ipc_ready` and `started status=ready`, logged clipboard unavailability, and created its Unix IPC socket.
- With the live compositor socket supplied, the service reached `clipboard_ready protocol=auto`.
- SIGTERM exited cleanly and removed the IPC socket in both cases.

Latest local validation (reported 2026-12-01, before client transport batch 3):

- `cargo fmt --check`: passed.
- `cargo test --locked`: all 789 tests passed across the reported test binaries (26 + 704 + 48 + 6 + 5).
- `cargo build --release --locked --bin cvb-service`: passed.
- `cargo build --release --locked --bin cvb`: passed.
- `git diff --check`: passed.
- `git status --short --branch`: clean; feature branch tracks origin.

Packaging audit:

- The Arch recipe is maintained locally at `~/Projects/cvb/PKGBUILD`, not in the repository.
- It currently builds both `cvb` and `cvb-service`.
- It declares `depends=('bash' 'wl-clipboard')`.
- The dependency is now obsolete in production code after the CLI-path migration in this branch. Remove `wl-clipboard` from the local recipe after the code and PTY test harness pass; the recipe itself is maintained outside this repository.

Phase 1 closure:

- The deterministic disconnect/reconnect test passed as part of the 789-test run. It verifies that the supervisor joins a failed owner, retries, starts a replacement owner, and shuts the replacement down.
- Full formatting, test, release-build and diff validation passed on the user's Arch build.
- Live tests confirmed operation both without a Wayland compositor and with the active compositor. The service remained ready without Wayland, connected with `protocol=auto` when Wayland was available, and removed its IPC socket on clean shutdown.
- A live compositor restart was not separately exercised; deterministic supervisor recovery coverage is the accepted Phase 1 lifecycle test.
- The 0.8.5 local Arch package still declares `wl-clipboard`; update that external PKGBUILD to remove the dependency once this branch passes validation. The production source no longer needs either executable.

## Target architecture

```text
CVB terminal proxy (one per terminal)
  |-- PTY + Bash child
  |-- existing descriptor-3 Bash control channel
  |-- authenticated nonblocking IPC session -------------------+
                                                                |
systemd --user: cvb.service                                     |
  cvb-service                                                   |
    |-- session registry / authenticated IPC                    |
    |-- one shared native Wayland clipboard owner                |
    |-- serialized clipboard publication and recovery state     |
    +------------------------------------------------------------+
                              |
                       EXT data-control
                       WLR fallback
                              |
                         compositor
```

Only `cvb-service` owns a Wayland data-control connection/source. CVB terminal clients remain independent and continue to own their PTYs, capture/transcript logic, focus policy and per-session saved buffers. A terminal disconnect must not destroy a clipboard selection already published by the service.

## Implementation phases

### Phase 1 — Service-owned native clipboard lifecycle <badge>COMPLETE</badge>

- Integrate the existing Wayland clipboard engine into `cvb-service`; the probe remains diagnostic/test tooling, not a second production owner.
- Make Wayland availability optional. Service startup, session registration and health must work without `WAYLAND_DISPLAY`; compositor loss must not terminate the service.
- Add bounded reconnect/backoff and cleanly replace stale Wayland objects on disconnect/reconnect.
- Keep EXT preferred and WLR fallback, preserve current MIME offers and transfer limits, and retain the existing bounded reader/request queues.
- Ensure service shutdown releases the clipboard owner and joins its worker within a bounded deadline.
- Endpoint policy documented and implemented: connect only to the endpoint selected by the inherited Wayland environment; do not silently choose among multiple compositor endpoints.

### Phase 2 — Authenticated clipboard IPC

Implementation contract (approved design baseline; wire implementation follows in small testable batches):

Server-side batches 1–2 are implemented and validated. Client transport batch 3 is pushed; local validation is pending.

- Added an authenticated clipboard backend interface to the IPC server and connected the production server to the native clipboard supervisor.
- The supervisor now exposes a bounded four-entry request queue for clipboard reads and writes. It accepts requests only while a Wayland owner is ready; requests admitted just before owner loss are failed and drained rather than replayed after reconnect.
- Added server-side authenticated clipboard read handling. The response begins with fixed-size metadata distinguishing no offer from an empty offer, followed by ordered, bounded chunk frames.
- Added server-side authenticated write-begin and ordered chunk handling. Declared size is checked before allocation, the two-transfer global admission cap is enforced, and publication occurs only after exact-length assembly.
- Added request-ID matching, malformed chunk rejection, transfer deadlines, bounded write deadlines, and authenticated cancellation scoped to the active connection/request.
- Added integration tests for authenticated multi-chunk read/write, absent versus empty clipboard offers, unregistered and wrong-token requests, cancellation, oversized writes and out-of-order chunks.
- Read and write transfers share the two-slot global admission counter. Reads use one clipboard snapshot and deadline-bounded response writes; writes enforce an absolute receive deadline and do not publish partial or malformed data.
- The supervisor request queue is bounded at four. A readiness gate prevents requests from being queued while the owner is unavailable; requests racing with owner loss are rejected and drained rather than replayed after reconnect.
- Added the shared transfer module to the diagnostic `clipboard_probe` binary as well as both production binaries, so every target compiling the native supervisor sees the same limits.
- Added a nonblocking client-side clipboard transfer state machine to the existing authenticated `SessionClient`: read metadata and ordered chunks are validated and assembled under the 16 MiB cap; writes stream one bounded chunk frame at a time without building a second full-size framed copy.
- Client transfer responses validate operation and request IDs, distinguish absent from empty offers, retain an absolute transfer deadline, and surface completion through a result API. The proxy poll timeout now accounts for active transfer deadlines.
- Added client tests for multi-frame reads, absent/empty offers, authenticated ordered multi-chunk writes, mismatched request IDs and transfer expiry. The user validated the client transport batch locally: formatting, all test binaries, both release builds and diff checks passed.
- Added `src/clipboard_dispatch.rs` as the proxy-side asynchronous publication state owner. It allows one in-flight write and retains only the newest pending capture. A failure before the IPC transfer starts restores the in-flight capture; an uncertain disconnect discards that in-flight write rather than replaying it, while preserving any newer pending capture. Ten deterministic state tests cover focus/registration gating, single-flight behaviour, newer-capture ordering, acknowledgement, explicit failure, uncertain disconnect and unexpected results.
- Connected command-capture publication and repaste dispatch to the existing nonblocking `SessionClient`. The proxy starts a write only for a registered session while its terminal is focused, advances it through the existing POLLIN/POLLOUT loop, and consumes the server acknowledgement without blocking PTY processing. A write that fails before the IPC transfer starts is restored to pending. Once a write has started, neither a server rejection nor a connection loss/deadline is automatically replayed; the session-local saved buffer remains available for explicit repaste, while any newer capture queued during the transfer remains eligible.
- The asynchronous bridge is an initial integration batch, not Phase 2 closure. Normal command captures, repaste dispatch, screen-hotkey captures, patch reports and patch-picker review bundles now enter the same focused, authenticated, nonblocking `ClipboardDispatch` path.
- Replaced the interactive oversized-capture pager's blocking clipboard/key loop with a proxy-poll-loop state machine. It publishes one chunk at a time through authenticated native IPC and accepts navigation only after the service acknowledges that part. Space, Left/Right, `q`, Ctrl+C, progress display and the original final-part semantics are preserved. Escape/CSI/SS3 input is decoded incrementally with a poll deadline. Stdin polling is paused while a chunk is being published, and the pager reads one key byte at a time, leaving subsequent keystrokes in the terminal queue for the normal shell input pipeline after exit. The PTY continues servicing shell output, signals, focus reports, hotkeys and IPC while the pager is active. Temporary terminal mode is restored on completion, cancellation, publication failure, disconnect and proxy exit; the progress line is redrawn after PTY output and the shell prompt is redisplayed on exit when Bash is idle (no redraw sequence is sent to a foreground application).
- Pager chunks have priority over ordinary pending captures without replacing them. A failed part retains the original capture only if no newer capture arrived; uncertain disconnects never replay a possibly published part. The original complete capture remains the session's repaste buffer.
- Migrated startup context initialization, `cvb FILE` bridging and shutdown-time incomplete command-block publication to authenticated `SessionClient` native read/write IPC. Startup registers once, publishes the manual, then transfers that same registered client into the parent PTY proxy; the forked Bash child closes its inherited descriptor. The one-shot file-bridge and shutdown paths use a temporary registration. No production `wl-copy`/`wl-paste` subprocess remains. Startup's oversized manual pager still uses its synchronous key loop and should be moved into the proxy poll loop in a follow-up.
- Added blocking wrappers only for one-shot operations outside the PTY proxy; the interactive proxy remains readiness-driven and nonblocking. Unit tests cover blocking registration plus authenticated native clipboard read/write. The CLI, patch-paste and PTY integration harnesses now use a small authenticated fake IPC service instead of fake `wl-copy`/`wl-paste` executables.
- Report-paste suppression deliberately performs no blocking clipboard I/O in the PTY event loop. The process-local displaced-offer state is transitional; safe cross-session restoration must be implemented as a service-owned Phase 3 operation. The PTY recovery assertions are gated by `CVB_TEST_SERVICE_RECOVERY=1` until that work lands.
- This migration batch has not yet been validated locally. Run formatting, all tests, release builds, the CLI and patch-paste integration scripts, and a live Arch/Wayland test before considering Phase 2 closed.


- Added `src/clipboard_ipc.rs`, shared by the client and service binaries.
- Defined the additive clipboard operation IDs and bounded status vocabulary without changing REGISTER/UNREGISTER/PING or the existing protocol version.
- Centralized the 64 KiB frame ceiling, 16 MiB transfer ceiling, 60 KiB canonical chunk size, two-transfer admission target, four-entry request queue target and transfer deadlines.
- Added explicit read metadata that distinguishes no clipboard offer from an empty clipboard payload.
- Added borrowed chunk production and bounded ordered chunk assembly, including exact declared-length validation.
- Added tests for absent/empty/nonempty metadata, invalid metadata, zero-length payloads, exact 16 MiB boundary, chunk ordering, duplicate/empty/oversized/short chunks and incomplete transfers.
- The protocol primitives are now consumed by both server dispatch and the client transfer state machine. Proxy capture/publication integration, end-to-end production tests and final removal of transitional dead-code allowances remain outstanding.

**Authentication and compatibility**

- Keep the existing Unix socket, peer UID/PID checks, registered connection identity and constant-time 32-byte session-token comparison.
- Add clipboard operations only to an already registered connection. Authenticate the operation's initial request payload before reserving memory, accepting transfer chunks, or touching the Wayland clipboard.
- Keep the existing protocol version and 20-byte frame header for this additive extension. Existing REGISTER, UNREGISTER and PING operation numbers and their payloads remain unchanged.
- Assign dedicated operation numbers to clipboard read, clipboard write-begin, clipboard write-chunk and transfer cancellation. Reject unknown operations and malformed sequencing.
- A connection may have at most one clipboard transfer in flight. A nonzero request ID identifies the complete transfer; every chunk and terminal response must use that same ID. A second begin while a transfer is active is rejected.

**Bounded transfer framing**

- Keep `MAX_FRAME_SIZE = 64 KiB` for every frame, including clipboard traffic. Use a conservative 60 KiB maximum chunk payload so headers and operation metadata never push a frame over the bound.
- Reuse the native clipboard engine's existing 16 MiB maximum transfer size; reject larger lengths before allocation or clipboard access.
- Clipboard read: client sends an authenticated read request. Server returns a fixed-size status/length metadata response, then zero or more bounded data frames with the same request ID. A distinct length sentinel represents “no clipboard offer”; length zero represents a present empty payload.
- Clipboard write: client sends an authenticated begin request containing the declared total byte length. It then sends ordered chunk frames. Server validates request ID, operation, nonempty chunk size, cumulative length and exact final length before passing the completed buffer to the clipboard owner. The server acknowledges only after the native owner confirms publication.
- Do not allocate the declared body until authentication and transfer admission succeed. Do not grow a buffer beyond the declared, validated size.

**Admission, time and cancellation**

- Limit clipboard transfers globally to two concurrent transfers per service (maximum 32 MiB of in-flight server-side clipboard payload buffers), and limit the supervisor request queue to four entries. Excess work receives a bounded BUSY response; it must not block session registration, PING or unrelated clients.
- Apply a 15-second absolute deadline to each transfer, plus the existing five-second per-frame completion bound and two-second socket write bound. A peer that stalls between chunks cannot extend the absolute deadline by trickling bytes.
- Client disconnect, peer process exit, service shutdown, malformed chunk sequence and deadline expiry abort the active transfer and release its admission permit and buffer.
- Provide an explicit cancellation operation for a live request. Cancellation is scoped to the authenticated connection and active request ID; it cannot cancel another session's work.
- Keep clipboard owner commands serialized by the existing native service queue. If Wayland is unavailable, return a clear unavailable status promptly; do not queue a write to publish unexpectedly after a later compositor reconnect.

**Client readiness and response handling**

- Preserve the existing readiness-driven proxy poll loop. No clipboard request may perform blocking socket I/O on the PTY/proxy thread.
- Keep one in-flight transfer per session initially. The client state machine advances bounded frames on POLLIN/POLLOUT, validates every response operation and request ID, and applies the same absolute deadline.
- A read result is accumulated only up to the validated 16 MiB maximum. Upload chunks are emitted incrementally; do not construct a second full-size framed copy of the body.
- If the connection is lost or a transfer times out, fail that request exactly once, discard partial data, revoke/re-register through the existing reconnect path, and never replay an uncertain clipboard write automatically.
- The Bash descriptor-3 control channel remains entirely separate. The IPC socket and token remain in the proxy process and are never inherited by Bash.

**Test requirements before Phase 2 closes**

- Authenticated read/write success; missing registration; wrong token; wrong UID/PID; request-ID mismatch; unsupported operation; malformed metadata and chunk order.
- Boundary sizes: absent clipboard, empty clipboard, one byte, one full chunk, chunk boundary ±1, exactly 16 MiB and 16 MiB + 1.
- Reject zero-length intermediate chunks, oversized chunks, declared/actual length mismatch, duplicate begin, interleaved request IDs and cancellation for the wrong ID.
- Admission limit and bounded queue under concurrent sessions; verify memory reservations are released on success, error, timeout, cancellation and peer exit.
- Absolute deadline against slow-trickle senders and blocked readers/writers.
- Proxy responsiveness while large transfers progress; unrelated PTY input/output, signals and keyboard events must continue to be serviced.
- Native service unavailable/reconnecting behaviour; no stale clipboard write is published after reconnect.
- Preserve all existing session registry, descriptor isolation and Phase 1 lifecycle tests.


### Phase 3 — Shared clipboard arbitration and silent recovery

- Move published-content identity and displaced-offer recovery into the single service authority. Serialize snapshot/publish/recovery decisions so concurrent CVB sessions cannot race each other's clipboard ownership.
- Preserve the safety rule: restore the displaced offer only when the current selection still matches the CVB publication being recovered. If the user has copied something else, never overwrite it.
- Keep each terminal's last completed CVB buffer session-local for repaste. Do not confuse that saved buffer with the globally displaced external clipboard.
- Adapt `ReportPasteGuard` to ask the service to restore the displaced offer when it suppresses CVB's own output. Suppression must work for fragmented bracketed pastes and timeout/oversize paths.
- Remove the user-facing “Own report detected” warning. Keep structured debug diagnostics.
- Cover races: another session publishes, the user copies new content, the original CVB report is pasted in fragments, restoration fails transiently, and the service reconnects.

### Phase 4 — Ctrl+C repaste at an empty primary prompt

- Use Bash's Readline context to determine whether the editable command buffer is empty; do not infer emptiness from selection state or a best-effort terminal screen scrape.
- Track primary versus continuation prompt explicitly. The primary prompt's empty line may trigger repaste; an empty PS2/continuation line must not.
- Only intercept Ctrl+C in the interactive Readline path. While a command/program is running, the normal terminal interrupt must remain untouched.
- If the buffer is non-empty, preserve Bash's normal Ctrl+C line-cancel semantics. If no saved buffer exists, preserve normal Ctrl+C behaviour.
- Reuse the existing repaste request path and session-local saved buffer; do not inject CVB's own report into the shell command line or history.
- Test emacs and vi Readline modes, typed text, cursor edits, history recall, empty continuation prompts, running foreground commands, no saved buffer, and repeated repaste.

### Phase 5 — Release hardening and 0.9.0 packaging

- Remove all production calls and package dependencies on `wl-copy`/`wl-paste`; search the entire repository and packaging scripts to prove no fallback path remains.
- Test four or more concurrent CVB terminals, service absent at startup, compositor absent, compositor restart, service restart, clipboard reads/writes, large transfers, user clipboard replacement, silent own-report suppression, and Ctrl+C behaviour.
- Run `cargo fmt --check`, `cargo test --locked`, release builds for `cvb` and `cvb-service`, package build/install checks, `git diff --check`, and live Arch/Wayland tests.
- Update the 0.9.0 release notes and user documentation only after the implementation and packaging pass.

## Acceptance criteria

CVB 0.9.0 is ready only when:

1. Normal CVB operation and session registration work without a Wayland compositor.
2. All production clipboard reads/writes use the one service-owned native Wayland connection; no `wl-copy`/`wl-paste` subprocess or dependency remains.
3. Concurrent sessions cannot clobber one another's clipboard ownership or recovery state.
4. Pasting CVB's own output into a CVB terminal is silently suppressed and restores the displaced clipboard only if the CVB selection is still current.
5. Ctrl+C republishes the saved session buffer only at an empty primary prompt; elsewhere it retains expected Bash/foreground-process interrupt behaviour.
6. Existing Phase 3 session identity, descriptor isolation, reconnect and lifecycle guarantees remain passing.
7. The service owns clipboard publication beyond the lifetime of the terminal that created it.
