# Clipboard focus integrity

Status: design checkpoint; implementation and native qualification pending.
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

Open owner decision: recommend retaining old deferred output for explicit repaste instead of automatically publishing on focus regain. Earlier policy allowed deferred publication on regain; do not silently change that policy. Resolve before implementation of deferred dispatch.

## Implementation batches

1. Complete audit and establish focus evidence and shared ownership. Remove fail-open defaults and distinguish unknown from confirmed focus. Determine how initial focus can be established without assuming it.
2. Add service-owned authorization and revocation. Bind requests to session identity, intent and focus generation. Revalidate at the native selection boundary, including queued operations. Define definite rejection versus uncertain outcome.
3. Migrate all publication paths to the shared authority. Remove independent automatic publication bypasses. Preserve local capture, explicit operations and pager behaviour. Resolve the deferred-output policy with the owner.
4. Add regression coverage and run complete native qualification. Keep the changes in one PR; do not merge without owner approval.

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
