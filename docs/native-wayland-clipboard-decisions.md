# Native clipboard: phase 1 decisions

Status: protocol and client library direction approved; runtime prototype and lifecycle decision pending.

## Runtime evidence

RediWM runtime probe (2026-11-30):
- wl_seat v9
- wl_data_device_manager v3
- zwlr_data_control_manager_v1 v2
- ext_data_control_manager_v1 v1

These globals confirm discovery capability, not successful transfers.

## Accepted decisions

CVB will implement a native Wayland client directly with wayland-client, not wrap wl-clipboard-rs. Prefer ext-data-control-v1; negotiate wlr-data-control-v1 when ext is unavailable. Do not use focus-dependent wl_data_device as a background workaround. No rendering surface is needed.

Candidate dependency families: wayland-client 0.31, wayland-protocols 0.32 (client, staging), wayland-protocols-wlr 0.3 (client). Resolve compatible exact versions through Cargo in the prototype; no manifest/lockfile changes in this decision commit.

References:
- https://docs.rs/wayland-client/latest/wayland_client/
- https://docs.rs/wayland-protocols/latest/wayland_protocols/
- https://docs.rs/wayland-protocols-wlr/latest/wayland_protocols_wlr/

## Event loop and lifetime

Use generated protocol bindings and an independently serviced event loop with nonblocking transfer pipes, bounded requests, cancellation and explicit source lifetimes. Use prepare_read, poll, dispatch_pending and flush with backpressure handling. Avoid unbounded roundtrips, including during initialization. Track source cancellation and observed selection generations; do not infer ownership solely from bytes. No atomic compare-and-swap guarantee is assumed.

Prototype owner lifetime separately from CVB's PTY loop. Compare a native owner helper against an on-demand shared service; ensure one-shot exit, blocked chunk pager, concurrent sessions, repeated paste and external replacement work. No permanent daemon unless justified. Keep recovery policy session-local.

## Remaining phase 1 gate

Build an isolated prototype, verify ext and forced wlr paths on RediWM, transfer exact text bytes in both directions using independent clipboard clients, verify owner lifetime and cancellation, measure stalled-transfer behavior, inspect compositor source for protocol behavior and record the final lifecycle decision. Resolve dependency versions and lockfile in the prototype. Keep production clipboard and release baseline untouched until the gate passes.

No native clipboard implementation or runtime transfer validation is claimed by this document.
