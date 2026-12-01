# CVB Master Client Integration Plan

Status: Phase 2 and Phase 3 validated on Arch Linux; Phase 3 review recorded with targeted test-strengthening follow-ups
Branch context: `feat/session-registry`
Scope: connect the existing CVB terminal proxy to the implemented master session registry.

## 1. Purpose

The master service now has a versioned Unix-socket IPC endpoint and a session registry. The next step is to make each ordinary CVB terminal session register with that service.

This phase establishes authenticated session identity and connection lifecycle only. It does not move capture, clipboard, focus, transcript, or command execution responsibilities into the master.

The existing terminal workflow must remain usable when the service is absent or temporarily unavailable.

## 2. Current implementation baseline

The implementation has been inspected at the `feat/session-registry` branch head when this plan was written.

Existing service-side pieces:

- `cvb-service` is a separate binary.
- A systemd user unit is provided at `systemd/cvb.service`.
- The service listens at `$XDG_RUNTIME_DIR/cvb/service/cvb.sock`.
- The service creates and verifies private runtime directories (0700) and protects socket ownership.
- IPC protocol v1 uses a 20-byte binary header: magic `CVBI`, version, operation, request ID, and payload length, all multibyte header fields big-endian.
- Maximum IPC payload is 64 KiB.
- Operations currently implemented are REGISTER, UNREGISTER, and PING.
- REGISTER returns a status, protocol version, 64-bit session ID, and 32-byte random authentication token.
- PING and UNREGISTER authenticate the connection using the token plus the peer UID and PID obtained by the service.
- The server uses `SO_PEERCRED` and `SO_PEERPIDFD`. The latter requires Linux 6.5 or newer; the current server rejects connections if a kernel-bound peer pidfd cannot be obtained.
- A connection-scoped revocation guard removes its session when the client connection handler exits, including unwinding through a panic.
- The service currently handles registration and authentication only. It does not yet maintain focus, clipboard, capture, transcript, or heartbeat-expiry state.

Existing client-side pieces:

- `src/pty.rs::run_pty()` creates the PTY and forks the shell.
- The parent branch owns the terminal proxy and its poll loop.
- The child branch execs Bash.
- The existing Bash control channel is a separate socketpair installed as descriptor 3 and exposed through `CVB_CONTROL_FD`.
- The proxy already polls that control descriptor alongside stdin, PTY output, signals, keyboard input, and keybind changes.

The master connection must remain separate from the Bash control channel.

## 3. Target architecture

One CVB terminal proxy process corresponds to one master session.

```text
Terminal emulator
      |
      v
CVB parent proxy  <---- Unix socket ---->  cvb-service
      |
      +---- PTY master
      |
      +---- Bash child
                 |
                 +---- existing descriptor-3 control socket
```

The parent proxy is the registering peer. The Bash child must not inherit the master socket or session token.

The master session represents the lifetime of the proxy connection. When the connection closes, the server revokes the registration. No separate server-side timeout is needed to detect ordinary process exit because the kernel-bound peer pidfd and socket lifecycle provide that signal.

## 4. Design decisions

### 4.1 Integration seam

Implement the client transport in a dedicated module, proposed path `src/client/ipc.rs` (or the repository's established client-module location if inspection during implementation shows a better fit).

Integrate it in the parent branch of `src/pty.rs::run_pty()`, after the fork. Do not establish the master connection before `forkpty()`: doing so risks inheriting the connected descriptor into the Bash child and makes the service observe the wrong process lifecycle.

The child branch must never receive the master connection, session ID, or token.

### 4.2 Protocol ownership

The client must implement the protocol that exists in `src/master/ipc.rs`. Do not implement the older JSON/hello protocol described in the historical Master Protocol drafts as part of this integration.

Keep the protocol definition and wire encoding compatible with the service's existing constants and tests:

- Magic: `CVBI`
- Version: 1
- Header size: 20 bytes
- Maximum payload: 64 KiB
- Operations: REGISTER (1), UNREGISTER (2), PING (3)
- Response operation: request operation ORed with `0x8000`
- Status values: OK, BAD_REQUEST, NOT_REGISTERED, INVALID_TOKEN, UNSUPPORTED

Use bounded frame parsing and exact request-ID matching. Reject malformed headers, unsupported versions, oversized payloads, truncated frames, unexpected response operations, and mismatched request IDs. Handle partial reads/writes and interrupted system calls correctly.

The 32-byte token is secret session material. Keep it in process memory only, never log it, never pass it through environment variables, and do not write it to disk.

### 4.3 Session lifecycle

On successful connection:

1. Connect to the service socket.
2. Send REGISTER with an empty payload.
3. Validate the response operation, request ID, status, protocol version, exact response length, and nonzero/valid session identity as appropriate.
4. Retain the session ID and token in the parent proxy's client state.
5. Treat the connection as registered only after all response checks pass.

For an authenticated PING, send the token as the payload and validate the matching response. UNREGISTER is a best-effort graceful close; socket close remains the authoritative cleanup path.

Do not assume that a successful local write means the service accepted a request. Only a validated response confirms it.

### 4.4 Poll-loop integration

Integrate the master descriptor into the existing parent proxy poll loop. Do not create a second terminal-reading loop or block the proxy waiting synchronously for service responses.

The poll loop must:
- Notice readable responses and validate them.
- Notice EOF, HUP, and socket errors.
- Keep terminal stdin and PTY processing responsive if the service stalls.
- Avoid spinning on a permanently readable failed descriptor.
- Bound any connect, registration, write, and response wait so service failure cannot freeze the terminal.

Keep the current terminal control socket (descriptor 3) and its message format unchanged.

### 4.5 Availability and reconnect policy

The master is initially an optional coordination service, not a prerequisite for ordinary CVB shell operation.

- If the service is not running, CVB starts and operates normally in standalone mode.
- Emit a concise diagnostic through the existing logging/diagnostic path; do not flood the terminal.
- Retry connection with bounded backoff while the terminal session remains alive.
- After reconnect, REGISTER a new session. Do not reuse an old session ID or token.
- A service restart invalidates the old connection and registration. Treat the new connection as a new registration.
- A failed registration must not leave the client in a partially registered state.
- Do not queue capture, clipboard, or other future master operations in this phase.

The initial retry policy should use capped exponential backoff with jitter. Exact values should be constants with unit tests; tune them during implementation rather than making the terminal proxy wait on an arbitrary long timeout.

PING is available in protocol v1. Use it only as a bounded connection/authentication check or diagnostic heartbeat if it adds value. Do not mistake PING for a server-enforced lease: the current registry does not expire sessions based on missed PINGs. Process death is detected through the connection and pidfd lifecycle.

### 4.6 Shutdown

On normal proxy shutdown, attempt authenticated UNREGISTER with a short deadline, then close the socket regardless of the outcome.

On abnormal termination, rely on socket closure and the service's peer-pidfd monitoring to revoke the session.

Cleanup must not delay terminal restoration or child reaping indefinitely. Preserve the current terminal-mode restoration and PTY child lifecycle guarantees.

## 5. Explicit non-goals

This integration must not:

- Change clipboard capture, ownership, publication, or paste behavior.
- Change the Bash descriptor-3 control protocol.
- Move the PTY capture engine into the service.
- Add focus reporting or focus arbitration.
- Add capture requests, transcript transfer, browser APIs, or persistent transcript storage.
- Make ordinary CVB startup fail because the master is unavailable.
- Add a separate daemon-side keyboard listener.
- Introduce JSON framing or replace the existing binary protocol.
- Persist session tokens or session state across service restarts.

Those are separate design and implementation decisions for later phases.

## 6. Implementation phases

### Phase 1 — Client IPC module (implemented baseline)

The initial client module is present at `src/client/ipc.rs`, registered through `src/client/mod.rs`, and included from `src/main.rs`. It implements the v1 binary frame format, request IDs, REGISTER validation, authenticated PING/UNREGISTER, and a session ID/token held in `SessionClient`. The initial client module had six focused unit tests; Phase 2 expanded this to nine. The pre-Phase-2 baseline reported 693 Rust tests plus 21 service tests passing.

**Historical limitation (resolved in Phase 2):** the initial client implementation used synchronous connect/read/write operations and could block the interactive proxy. The current implementation replaces that path with a nonblocking, readiness-driven state machine.

### Phase 2 — Nonblocking transport and PTY proxy integration

<details>

**Implementation and live validation — complete:**

- The client transport is now nonblocking and readiness-driven. It preserves partial writes and reads, verifies connect completion through `SO_ERROR`, handles interrupted/would-block operations, and enforces connect/registration deadlines.
- The PTY proxy creates the master client only inside the post-fork parent path. The Bash child never constructs or inherits the master socket or token.
- The existing six-descriptor proxy poll loop now includes the master socket as an optional seventh descriptor. Requested write readiness follows the client state; reconnect and connection deadlines contribute to the poll timeout.
- Master connection failure, timeout, EOF, `POLLERR`, `POLLHUP`, and `POLLNVAL` discard the old client and schedule a bounded retry. The IPC descriptor is removed before the next poll, preventing a persistent-HUP busy loop.
- Successful registration resets the capped reconnect backoff. The service remains optional; failures are recorded through the existing debug log and do not fail the proxy.
- Proxy shutdown closes the client socket without waiting for UNREGISTER. Socket closure remains authoritative for service-side revocation and cannot delay terminal restoration or child reaping.
- Added focused PTY tests for reconnect-deadline poll bounds and retry scheduling.
- Local validation on the target Arch Linux environment passed: `cargo fmt --check`, focused PTY poll tests (2), client IPC tests (9), the complete Rust suite (698), the separate service test suite (21), release builds for both `cvb-service` and `cvb`, and `git diff --check`. The formatting-only adjustment was committed as `f3f0952` (`Format master IPC poll handling`).
- Live integration confirmed that CVB remains usable when the service is absent, retries with capped exponential backoff (observed up to 30 seconds), and registers after the service becomes available without restarting the shell.
- Live service-restart testing confirmed that CVB detects closure of an established registered connection, continues operating its PTY while the service is unavailable, and automatically establishes a new registration after the service returns. The user explicitly confirmed shell commands remained usable during the outage.

**Phase 2 validation result:** all planned local checks and the two live availability/recovery scenarios passed. The service is optional to the interactive PTY lifecycle, and reconnect is automatic. Phase 3's broader service-backed lifecycle and adversarial regression matrix remains outstanding.

Deliverables, in this order:

1. **Refactor the client transport.** Implement nonblocking connect and REGISTER, the operations required to establish this phase's session identity. Represent connection progress explicitly (`Connecting`, `Registering`, `Registered`; absence of a client represents disconnected state). Preserve partial write offsets and partial frame reads across poll iterations. Handle `EINPROGRESS`, `EAGAIN`, `EWOULDBLOCK`, and `EINTR`; verify connect completion with `SO_ERROR`. Keep absolute connect/registration deadlines and capped exponential reconnect backoff with jitter. Do not add a background thread unless implementation inspection demonstrates that the existing poll loop cannot support the required state machine cleanly. PING is not needed for this phase, and shutdown relies on socket closure rather than a blocking UNREGISTER exchange.
2. **Integrate only in the post-fork parent.** In `src/pty.rs::run_pty()`, initialize the IPC client in `ForkptyResult::Parent`, after `forkpty()` has returned. The `Child` branch must not construct, receive, or inherit a master socket, session ID, or token. Keep the existing descriptor-3 control socketpair independent and unchanged.
3. **Extend the existing proxy poll loop.** `proxy()` currently polls six descriptors: stdin, PTY master, signal pipe, descriptor-3 control socket, keyboard monitor, and keybind watcher. Add the master IPC descriptor when present, with requested events derived from client state. Process connect completion, partial writes, and readable response bytes without blocking. Handle `POLLERR`, `POLLHUP`, and `POLLNVAL` deliberately; remove/disable a failed descriptor before retrying so it cannot cause a busy loop. Include the next reconnect/deadline instant in the poll timeout calculation.
4. **Degrade gracefully.** Service absence, restart, malformed response, or connection loss must never make `proxy()` fail or interrupt terminal input/output. Close the failed connection, discard its old token/session identity, and reconnect with a fresh REGISTER and fresh session ID. Do not queue future capture or clipboard operations in this phase.
5. **Shutdown.** Stop retries when the proxy is exiting. An authenticated UNREGISTER may be attempted only as a bounded best-effort operation if it can be completed without delaying terminal restoration or child reaping. Closing the socket is authoritative and already causes server-side revocation; never block shutdown waiting for UNREGISTER.

</details>

### Phase 3 — Lifecycle and regression coverage

Add integration tests using the real service process and temporary runtime directory/socket.

**Phase 3A — real-service process coverage (implemented and validated):**

- Added `tests/master_ipc_process.rs`, an integration test target that launches the actual `cvb-service` binary with an isolated, mode-0700 `XDG_RUNTIME_DIR`.
- The first scenario registers two independent socket connections against the real service process, verifies distinct session IDs and tokens, authenticates each connection, rejects cross-session token use, confirms a failed authentication does not damage the legitimate session, explicitly unregisters one session, and verifies the other remains usable.
- The second scenario stops and restarts the actual service process against the same runtime directory, then verifies that the restarted service accepts a fresh registration and authentication.
- Existing service unit tests already cover four concurrent connections, token isolation, duplicate registration, explicit and abrupt revocation, and the inherited-descriptor/pidfd attack. Existing client unit tests cover fragmented registration responses and partial writes. Phase 3 will retain those focused tests and add process-boundary coverage where it materially improves confidence rather than duplicating unit-only assertions.
- Arch Linux validation completed: `cargo test --locked` passed (698 unit tests, 21 service tests, and 2 real-service-process integration tests); release builds for both binaries passed; `git diff --check` passed; the feature worktree was clean. Phase 3A is complete.

**Phase 3B/3C — protocol and descriptor hardening (implemented and validated):**

- Added a client IPC unit test requiring the master socket descriptor to carry \`FD_CLOEXEC\`, so it cannot leak into an executed program if future refactoring changes process setup.
- Added malformed REGISTER-response cases for wrong operation, mismatched request ID, non-OK status, and inconsistent payload length. Each must fail registration and leave the client outside \`Registered\`.
- Code inspection confirms \`SessionClient::connect()\` is called from the proxy, which is entered only in the \`ForkptyResult::Parent\` branch. The Bash child branch drops the parent control endpoint and execs Bash before the proxy creates any master IPC connection. The close-on-exec test provides a descriptor-leak guard.
- Existing service tests exercise inherited-socket duplication across fork: the original peer exits while a child retains the inherited descriptor, and the service must reject the child's attempt to reuse the dead peer's registration.

**Real CVB proxy lifecycle coverage — implemented and validated:**

- Added \`tests/master_proxy_lifecycle.rs\`, which launches the actual \`cvb\` binary attached to a controlling PTY and launches the actual \`cvb-service\` binary with a private temporary runtime directory.
- Starts a CVB proxy before the service exists, verifies an interactive shell command completes, then starts the service and waits for the proxy to register without restarting the shell.
- Starts a second concurrent CVB proxy and verifies both live proxies receive distinct session IDs.
- Abruptly kills the first proxy, waits for the service's \`session_revoked\` event, verifies the second session was not revoked, and executes another command in the surviving PTY.
- Stops the master service while the second proxy remains interactive, executes a command during the outage, restarts the service against the same runtime directory, and waits for a second successful registration event.
- Executes another command after re-registration, exits the surviving shell normally, and verifies the restarted service revokes its session.
- PTY output assertions use a per-process environment sentinel plus a changing sequence number. The expected output is not present in the echoed command line, avoiding a false positive from terminal input echo.
- Service restart validation counts a new registration event rather than requiring a numerically different session ID: the service's process-local session ID counter can restart at its initial value after a daemon restart.
- All four real-proxy lifecycle tests passed in the consolidated Arch Linux validation recorded in Section 13.


Required scenarios:
- One terminal registers and receives a session ID.
- Two concurrent terminals receive distinct session IDs.
- Each connection can authenticate only with its own token.
- Normal shell/proxy exit revokes its session.
- Abrupt proxy termination revokes its session.
- Closing an inherited duplicate descriptor cannot keep a session alive after the original peer exits (service-side pidfd behavior).
- Service unavailable at CVB startup does not prevent a usable shell.
- Service becomes available later and the client registers.
- Service restarts while CVB remains open; the client registers a fresh session.
- Registration and frame responses fragmented across arbitrary reads are reconstructed correctly.
- Partial writes resume correctly after `EAGAIN`.
- Connect, registration, and frame deadlines expire without stalling the PTY proxy.
- Invalid magic/version/operation/request ID/status/payload length never creates a locally authenticated session.
- Bash child has no master socket descriptor and receives no master token (inspect descriptors in the child-side test, not merely parent bookkeeping).
- Master IPC `POLLHUP`/`POLLERR` is removed before reconnect and cannot cause a poll spin.
- Existing control-channel, PTY, clipboard, and command lifecycle tests remain green.

## 7. Acceptance criteria

The integration is complete when:

1. A normal CVB terminal proxy registers exactly one session with the running service.
2. Two independent CVB terminals register as distinct sessions.
3. The service can authenticate PING and UNREGISTER only for the matching connection credentials and token.
4. Session revocation occurs on normal and abnormal proxy exit.
5. Service absence or restart never makes the interactive shell unusable.
6. Reconnection always creates a fresh registration.
7. The Bash child does not inherit the master IPC connection or token.
8. The existing descriptor-3 Bash control protocol is unchanged.
9. No clipboard/capture behavior changes are included in the integration commits.
10. Unit, service/client integration, PTY lifecycle, and existing regression tests pass.

## 8. Risks and implementation notes

- **Linux requirement:** `SO_PEERPIDFD` is required by the current service. On kernels that do not support it, the service currently rejects clients. Preserve that explicit failure; do not silently weaken peer identity to PID-only checks as part of client integration.
- **Socket path security:** use the exact runtime path and private-directory assumptions enforced by the service. Do not invent a fallback socket in `/tmp`.
- **Fork safety:** create/connect the master socket only in the parent branch. Keep the child branch free of master client state.
- **Poll-loop correctness:** service EOF/HUP handling must remove or disable the failed descriptor before retrying, avoiding a busy loop. The current proxy has six polled descriptors; master IPC becomes an optional seventh.
- **Current client limitation:** the initial `SessionClient` is blocking and must be refactored before PTY integration. Its current two-second socket timeouts are not an acceptable substitute for nonblocking poll integration.
- **Shutdown ordering:** terminal restoration and child reaping take priority over a best-effort UNREGISTER.
- **Protocol drift:** client and service constants should be tested against shared golden frames or equivalent cross-module tests so changes cannot silently desynchronize them.

## 9. Relationship to existing design documents

This plan describes the immediate implementation step for the already-started master service and session registry.

The documents in this directory titled **CVB Master Protocol — Draft 0.2** and **Draft 0.3** describe a broader proposed capture/transcript architecture and contain an earlier JSON-based control protocol. They remain historical design material; their message framing must not be mistaken for the binary protocol currently implemented in `src/master/ipc.rs`.

Before implementing future focus, capture, clipboard, or transcript features, reconcile those drafts with the actual service protocol and the decisions recorded in this plan. Do not expand this client-integration change to resolve those broader design questions.

## 10. Execution order

1. Review the plan against the current service implementation — completed.
2. Implement the nonblocking client transport and focused partial-I/O/deadline tests — completed.
3. Integrate the client into the post-fork parent and existing PTY poll loop — completed and pushed.
4. Validate PTY poll/retry tests, the complete Rust/service test suites, formatting, and both release builds — completed (2 focused PTY poll tests; 9 client IPC tests; 698 Rust tests; 21 service tests; both release binaries).
5. Review the integration diff for parent-only ownership, service-unavailable behavior, reconnect handling, and shutdown ordering — completed by source review.
6. Run live Arch Linux validation for service absence, continued PTY operation, late service availability, and service restart/re-registration — completed.
7. Add a real-service-process integration harness for registration, token isolation, independent revocation, and service restart — implemented in `tests/master_ipc_process.rs`; local validation pending.
8. Add client-side close-on-exec and malformed-registration response regressions — implemented; local validation pending.
9. Add real CVB proxy/PTY process coverage for offline startup, late service availability, concurrent sessions, independent abrupt revocation, service restart/re-registration, PTY continuity, and normal-exit revocation — implemented in `tests/master_proxy_lifecycle.rs`; local validation pending.
10. Run the new proxy lifecycle integration test on Arch Linux, then run formatting, the full unit/service/process integration suites, and both release builds.
11. Commit/push each checkpoint separately so failures can be isolated and reviewed.

## 11. Phase 2 validation record

**Environment:** Arch Linux, x86_64, Linux `7.3.6-zen1-1-zen`.

**Automated checks:**

- `cargo fmt --check` — passed after the formatting-only change.
- `cargo test --locked master_ipc_poll_tests -- --nocapture` — 2 passed.
- `cargo test --locked client::ipc::tests -- --nocapture` — 9 passed.
- `cargo test --locked` — 698 passed.
- Separate service test binary — 21 passed.
- `cargo build --release --locked --bin cvb-service` — passed.
- `cargo build --release --locked --bin cvb` — passed.
- `git diff --check` — passed.
- Formatting cleanup committed and pushed as `f3f0952` (`Format master IPC poll handling`); working tree was clean afterward.

**Live scenarios:**

1. **Service absent at CVB startup:** CVB launched successfully, and interactive shell commands (`echo`, `pwd`, and `printf`) completed normally. Logs showed repeated `master_ipc_disconnected registered=false` events and retry intervals increasing to the 30-second cap.
2. **Service becomes available later:** without restarting CVB, the client emitted `master_ipc_connecting` followed by `master_ipc_registered`.
3. **Service restarted during an active CVB session:** the client logged `master_ipc_disconnected registered=true`, continued retrying while the service was absent, then connected and registered again after the service restarted. The user confirmed that shell commands remained usable during the outage.

**Conclusion:** Phase 2 acceptance criteria concerning parent-side integration, optional service availability, PTY continuity, and automatic fresh registration after reconnect are validated. Phase 3 remains necessary for multi-terminal identity, token isolation, revocation edge cases, child descriptor inheritance, fragmented/partial I/O, malformed-frame handling, and broader service-backed regression coverage.


## 12. Phase 3 batch execution and validation cadence

Phase 3 is being executed in coherent implementation batches. Related changes may be committed directly to the feature branch in several logical commits, then pulled and validated together on the target Arch Linux machine. This reduces repeated full-suite runs without weakening review or acceptance criteria.

Each batch must:
- Stay within one cohesive failure or security domain.
- Be reviewed against the protocol and current implementation before the next batch begins.
- Include focused regression tests and update this plan with implementation status.
- Receive static/source review before being handed over for local validation.
- Remain explicitly marked **validation pending** until the user runs the requested checks on the target machine.

### Batch 1 — Protocol fault injection

**Implemented and validated on `feat/session-registry`.**

Added real-service-process fault-injection coverage for:
- Invalid frame magic.
- Unsupported protocol version.
- Declared payload larger than the 64 KiB limit.
- EOF during a frame header.
- EOF during a frame payload.
- Unknown operation handling before and after registration.
- REGISTER with an invalid non-empty payload.
- Continued operation of an unrelated authenticated session after malformed peers are disconnected.
- Successful registration of a fresh client after malformed connections have been rejected.

Expected behavior is connection-scoped containment: malformed framing closes only the offending connection; recoverable semantic errors receive their defined status and leave the connection state consistent; the service and unrelated sessions remain usable.

The batch deliberately does not change wire format, status codes, payload limits, or production behavior. It first establishes process-boundary regression coverage for the existing protocol contract.

### Batch 2 — Session authentication, isolation and resource limits

**Implemented on `feat/session-registry`; local validation pending.**

Added real-service-process coverage for:
- Empty, short, oversized, and same-length-but-wrong authentication tokens.
- Duplicate REGISTER rejection without replacing the original token or session.
- UNREGISTER closing the connection and preventing token reuse on another connection.
- Admission of exactly 64 concurrent registered clients and rejection of the 65th connection.
- Continued successful authentication for every admitted client after excess-connection rejection.

Existing cross-session replay coverage remains in `real_service_process_isolates_sessions_and_revokes_independently`.

### Batch 3 — Descriptor lifecycle and process isolation

**Source audit and focused regression coverage implemented and validated.**

The existing suite already covers the process-boundary cases without duplicating the fork harness:
- `inherited_socket_does_not_keep_dead_peer_session_alive` forks a real helper process, lets the original socket-owning peer exit, and verifies the surviving child cannot authenticate through its inherited descriptor because the service monitors the original peer pidfd.
- `master_socket_descriptor_is_close_on_exec` verifies the client descriptor carries `FD_CLOEXEC`.
- `session_guard_revokes_registration_during_unwinding` and `registry_revocation_is_idempotent` cover panic-safe, exactly-once registry cleanup.
- Added `connection_permit_releases_capacity_on_drop` to verify RAII releases a reserved connection slot.
- The real proxy lifecycle suite covers abrupt proxy death and service shutdown while another proxy remains interactive.

No production lifecycle code changed in this batch; it closes a direct unit-test gap in connection admission cleanup.

### Batch 4 — Reconnection, recovery and regression hardening

**Implementation, source review and consolidated Arch validation complete.**

- Added a client-side guard that rejects any unsolicited master IPC bytes after REGISTER has completed. Previously, a complete unexpected frame was rejected, but a partial unsolicited frame arriving in a later read could remain buffered without invalidating the connection.
- Added `registered_client_rejects_unsolicited_server_data` to cover that delayed partial-data case.
- Existing `repeated_master_restarts_do_not_duplicate_proxy_registrations` exercises three consecutive service restarts and verifies one fresh registration per process.
- Existing `proxy_exits_cleanly_while_master_is_offline` verifies the proxy can exit during an outage and a replacement proxy can register after service recovery.
- Existing PTY poll handling removes a failed IPC client before reconnect; Phase 2's live Arch Linux checks confirmed continued shell operation through service outages.

The consolidated Arch Linux validation passed; see Section 13.

**Validation cadence:** after all four batches have been implemented and source-reviewed, run one consolidated validation pass on the target machine: formatting, focused IPC and process integration tests, the proxy lifecycle suite, the full locked test suite, both release builds, and `git diff --check`. Any failure returns to a focused repair batch before another full validation pass.

## 13. Phase 3 review and validation record

**Validation environment:** Arch Linux, x86_64, Linux 7.3.6-zen1-1-zen, using the repository's locked dependencies and the system Rust/Cargo toolchain.

**Validated branch head:** d59b232, following the truncated-header fixture correction in 7f9939d. Local and remote feature branches were synchronized before validation.

### Consolidated validation results

The user successfully ran cargo fmt --check, cargo test --locked, release builds for cvb-service and cvb, git diff --check, and git status --short --branch.

| Test target / check | Result |
| --- | ---: |
| Main Rust unit-test target | 701 passed |
| Service test target | 22 passed |
| Real service IPC process tests (master_ipc_process) | 6 passed |
| Real CVB proxy lifecycle tests (master_proxy_lifecycle) | 4 passed |
| **Total automated tests** | **733 passed, 0 failed** |
| cargo fmt --check | Passed |
| Release build: cvb-service | Passed |
| Release build: cvb | Passed |
| git diff --check | Passed |
| Git working tree | Clean |

### Coverage review

**Protocol framing and fault containment — validated**
- The real service process rejects invalid magic, unsupported versions, oversized declared payloads, truncated headers, and truncated payloads by closing only the offending connection.
- Recoverable unsupported operations and malformed semantic requests return their defined statuses without poisoning a registered session.
- The inclusive 64 KiB payload boundary is exercised.
- A healthy authenticated session remains usable while malformed peers are rejected, and a fresh client can register afterward.
- The truncated-header fixture now constructs seven bytes of a 20-byte header rather than slicing seven bytes from the four-byte MAGIC constant.

**Authentication, session isolation and admission limits — validated**
- Independent connections receive distinct session IDs and random tokens.
- Cross-session, empty, short, oversized, and same-length incorrect tokens are rejected; failed authentication does not damage the legitimate session.
- Duplicate REGISTER does not replace the original session.
- UNREGISTER is terminal for that connection; its token cannot authenticate a different connection.
- The service admits the configured 64 concurrent connections and rejects the next peer without disturbing admitted sessions.

**Descriptor and process lifecycle — implementation reviewed; regression coverage validated**
- The service obtains peer UID/PID through SO_PEERCRED and requires the kernel-bound SO_PEERPIDFD; it does not fall back to PID-only identity.
- The inherited-socket fork test proves that a child retaining a duplicated socket cannot keep the original peer's registration alive or authenticate after the original peer exits.
- Registry revocation is idempotent and guarded during worker unwinding; connection admission capacity is released through RAII.
- The client master socket is verified to carry FD_CLOEXEC.
- Source review confirms the master client is created only when proxy() runs in the ForkptyResult::Parent branch. The Bash child executes before the proxy constructs the master connection, so the master socket and token do not exist at fork time in the child.

**Real proxy lifecycle and recovery — validated**
- A CVB proxy starts with no service and continues to execute shell commands; starting the service later causes registration without restarting the terminal.
- Two concurrent proxies receive distinct live session IDs.
- Abrupt proxy termination revokes only that proxy's session; the other proxy remains interactive. Normal shell exit revokes the remaining session.
- Stopping the service while a proxy is active does not interrupt PTY command execution; the proxy registers again after service restart.
- SIGKILL of the service exercises stale socket cleanup and successful recovery.
- Three consecutive service restarts produce one fresh registration per service process, without duplicate registrations or revocation of the surviving proxy.
- A proxy can exit cleanly while the service is offline; a replacement proxy can register after the service returns.

**Client transport and poll integration — implementation and focused tests validated**
- Client frame parsing retains fragmented headers and payloads; the nonblocking writer preserves its offset across partial writes and WouldBlock.
- Registration rejects mismatched response operation, request ID, status, and payload length, as well as zero session IDs and empty tokens.
- A registered client rejects unsolicited server data, including a partial unsolicited frame arriving after registration.
- Reconnect backoff is bounded, jittered, and reset after successful registration.
- PTY poll timeout tests verify that reconnect deadlines bound the poll wait. Source review confirms a failed IPC client is dropped before the next poll, removing the failed descriptor rather than repeatedly polling a persistent HUP.
- Service-side registration and partial-frame reads have absolute deadlines.

### Remaining test-strengthening items

The implementation and consolidated test suite pass. These are coverage improvements, not known production failures:

1. **Client connect/registration deadline expiry:** the client stores and checks absolute deadlines, and the PTY poll timeout is tested. The client test module does not yet directly force both Connecting and Registering states past their deadlines and assert expiry. Add deterministic unit tests for these transitions.
2. **Child descriptor inventory:** source control flow establishes that the child cannot inherit a master socket because the socket is created only in the parent after forkpty(); FD_CLOEXEC covers exec leakage. There is not yet a dedicated child-side /proc/self/fd assertion. Add one if the process harness can expose it without complicating PTY setup.
3. **Poll-spin assertion:** restart/recovery integration tests exercise HUP and reconnect behavior, and source review confirms the failed descriptor is removed before the next poll. There is no dedicated quantitative CPU/poll-iteration assertion for a persistent HUP. Consider a deterministic regression test if the poll loop is later factored to permit one.

### Phase 3 conclusion

Phase 3's four implementation batches and consolidated Arch Linux validation are complete. The real service, client transport, and real CVB proxy lifecycle tests all pass. The master remains optional to the interactive shell, registrations are connection-bound, malformed peers are contained, and service/proxy restarts recover without losing PTY usability.

The three items above remain explicit test-strengthening follow-ups. They do not represent observed failures, and no production behavior change is required to record the validated Phase 3 result. This is a source review plus automated regression validation of the stated Phase 3 scope, not a complete security audit.
