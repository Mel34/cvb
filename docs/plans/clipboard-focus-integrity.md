# Clipboard focus integrity

Status: batches 1–4 complete; native qualification passed. Awaiting owner review; not merged.
Date: 2026-12-10

## Problem

An unfocused CVB terminal can replace the clipboard with its command output. This can cause unintended command execution when the owner pastes the replaced payload. Protect clipboard integrity before improving publication liveness.

## Audit findings

Inspected master source; the specific incident has not been reproduced.

| ID | Finding | Priority |
| --- | --- | --- |
| A01 | Focus is checked before asynchronous transfer admission, not throughout transfer. src/pty.rs, start_pending_clipboard_write; src/client/ipc.rs, start_clipboard_write. | Critical |
| A02 | Conditional recovery has a separate admission path without an explicit focus check (src/pty.rs around line 3058). | High |
| A03 | Shutdown finalization uses process_with_service after the proxy event loop, with the last recorded focus state (src/pty.rs around line 4144). | High |
| A04 | Missing focus registry permits publication through is_none_or. Registry initialization can fail or be disabled. | Critical |
| A05 | FocusRegistry::with_dir initializes focused=true without a received focus report. | High |
| A06 | Automatic dispatch uses a local focus flag, not shared session arbitration. | Critical |
| A07 | FocusRegistry::handle ignores registry publication errors; stale entries can remain. | High |
| A08 | src/master/ipc.rs calls clipboard.write_text after transfer assembly (around line 1333) without focus authorization. Recovery likewise authenticates but does not check focus (around line 1500). | Critical |
| A09 | ClipboardDispatch::begin checks focus only at admission; no revocable focus generation is attached to the transfer. | Critical |

Remaining audit: PTY event ordering, focus mode lifecycle and initial evidence, all direct and indirect write callers, service supervisor and actual Wayland selection replacement boundary. Establish the compositor's available focus evidence. Do not treat authentication as focus authorization.

## Requirements

One shared service-owned publication authority for all clipboard mutations. Automatic publication requires current confirmed focus ownership; unknown, failed, stale or conflicting evidence must not grant permission. Focus loss revokes outstanding authorization. Validate session identity, intent, ownership and generation at the last available publication boundary. Retain rejected output locally. Never automatically replay an uncertain publication.

Cover normal captures, command blocks, ordered reports, pager chunks, repaste, recovery, shutdown, screen capture, file bridging and manual publication, including standalone commands. Explicit user actions require appropriate evidence of intent through the same authority; preserve deliberate global hotkey semantics without a general bypass. Clipboard reads do not require mutation authorization.

Resolved owner decision (2026-12-10, superseding the earlier deferred-output restriction): CVB is intentionally semi-automatic. Automatic publication has one user-facing authorization requirement — the publishing terminal must be focused. Output completing while the terminal is unfocused stays pending and is published automatically upon confirmed focus acquisition, including automatic pager resumption. Each new publication attempt obtains fresh authorization from the service; stale authorization is rejected without refreshing the original grant, and uncertain outcomes are never replayed automatically. Deliberate global actions (screen-capture hotkey, manual requests, standalone CLI copies) remain available through a separate explicit-intent policy — the authenticated session declares the user's intent, and the service authorizes that declaration without focus evidence; automatic captures can never declare it. Explicit repaste stays available but is never required merely because a command completed while its terminal was unfocused.

## Implementation batches

1. Complete audit and establish focus evidence and shared ownership. Remove fail-open defaults and distinguish unknown from confirmed focus. Determine how initial focus can be established without assuming it. — Done: the proxy starts without confirmed focus, rejects conflicting claims and invalidates evidence when reporting is interrupted or the mode changes.
2. Add service-owned authorization and revocation. Bind requests to session identity, intent and focus generation. Revalidate at the native selection boundary, including queued operations. Define definite rejection versus uncertain outcome. — Done: every production write and restore is bound to a `PublicationGrant` (registered session + focus generation, or explicit intent), revalidated after assembly and at the selection boundary; a definite `STATUS_UNAUTHORIZED` rejection tells the proxy a publication never happened.
3. Migrate all publication paths to the shared authority. Remove independent automatic publication bypasses. Preserve local capture, explicit operations and pager behaviour. — Done: command captures, command blocks, ordered reports, pager parts and shutdown finalization publish as automatic intent, waiting for confirmed focus and admitted afresh on each attempt; repaste (control and Ctrl+C), the manual request, the screen-capture hotkey and standalone CLI copies publish as explicit intent; pending output publishes automatically when focus is acquired, and the pager resumes then too.
4. Add regression coverage and run complete native qualification. Keep the changes in one PR; do not merge without owner approval. — Done: coverage includes unknown initial focus, focus loss during assembly, staleness after the supervisor queue, focus loss and reacquisition, session retirement, conflicting focus claims, selection generations, recovery admission, focused success and both data-control protocols. Native qualification (`scripts/test-native-qualification.py`) ran against the live compositor with an isolated service: the primary two-terminal scenario passed (an unfocused finishing command does not replace a sentinel copied elsewhere), pending output published automatically on confirmed refocus, explicit repaste still worked, and both ext-data-control and wlr-data-control passed lifecycle and cross-visibility checks. Not merged.

## Acceptance

- A runs a long command, owner switches to B and copies a payload, A finishes: payload unchanged.
- Focus changes during a large transfer: stale authorization cannot publish.
- Multiple background sessions finish: clipboard unchanged.
- Unfocused session exits: clipboard unchanged.
- Missing, conflicting or failed focus evidence: automatic publication denied.
- Background pager and recovery cannot replace clipboard without valid authorization.
- Focused fresh command completion and authorized explicit repaste still work.
- Test focus loss and regain, startup, registry failures, transfer rejection and uncertain outcomes.
- Test explicit screen capture, file bridging and manual publication.

Run cargo build, cargo test, git diff --check and native two-terminal verification. Use harmless sentinel text, not executable payloads, for clipboard comparisons.

## Limitations

Terminal focus reports are asynchronous. A service-side generation check cannot prove compositor focus at the exact instant of selection replacement if the focus event has not arrived. Investigate stronger compositor evidence; do not claim absolute protection from client-side checks alone. Native reproduction and qualification are pending.

Branch: fix/clipboard-focus-integrity
Worktree: ~/Projects/cvb-clipboard-focus-integrity
