# Phase 1B — native Wayland clipboard prototype

Approved 2026-11-30. Baseline v0.8.4; production clipboard remains unchanged.

## Structure and interface

Reusable modules under src/wayland_clipboard/{mod,connection,protocol,selection,transfer}.rs, opt-in src/bin/clipboard_probe.rs and integration tests. Prefer ext-data-control-v1, support forced wlr-data-control-v1. Share selection and transfer logic across protocol adapters.

Commands: info (globals and seats), types (MIME enumeration), read (exact bytes to stdout), write (stdin bytes, foreground owner initially), watch (metadata-only selection events). Global --protocol auto|ext|wlr. No payload logging or disk persistence.

## Stages

1. Dependency setup and compositor discovery.
2. Native clipboard reading.
3. Native publication and repeated paste serving.
4. Selection monitoring and ownership tokens.
5. Nonblocking transfers, deadlines, cancellation and backpressure.
6. Persistent ownership experiment: detached helper versus shared service.
7. Full validation and recorded lifecycle decision.

Commit and push each stage separately. Use a separate permanent local worktree. No production integration or release until acceptance.

## Constraints and acceptance

Start with 16 MiB snapshot bound and 750 ms snapshot deadline; bound discovery and transfer operations too. No unbounded round trips. Use protocol events and source identity, not byte equality. Distinguish absent, empty and non-text offers. Preserve Unicode, exact bytes and trailing newlines. Test both protocols on RediWM, external readers/writers, repeated/concurrent paste, external replacement, stalled transfers, owner cancellation, clipboard survival after publishing client exit, multiple sessions and all existing CVB regressions.

Stage 1B.1 must resolve compatible Cargo dependencies and lockfile, build the opt-in probe, discover both globals and seats, prefer ext automatically and support forced wlr with explicit unsupported errors. Discovery is not proof of transfer support. Keep production default build behavior unchanged; use an explicit optional feature for the probe. Record test results before advancing.
