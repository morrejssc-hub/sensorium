# Capture signal — what the screenshot source records, and what it doesn't

This note pins down a design choice that is easy to drift on: **the screenshot source captures what the user actually sees, not the bag of all windows the compositor knows about.**

## The decision

Per tick, per monitor, the source emits **one** `screenshot.frame` envelope containing:

- the composited monitor image (WebP, content-addressed blob), and
- metadata for the **focused window** on that monitor (`active_window`: id, pid, app name, title, geometry).

It does **not** capture per-window pixmaps, even though `xcap::Window::all()` makes that trivial.

## Why not per-window screenshots (the screenpipe-style approach)

1. **Signal vs. noise.** The user's attention boundary is the visible pixels on each monitor. An occluded window contributes nothing to "what was the user looking at." Recording it makes a downstream LLM think the user was looking at five things at once.
2. **Background churn pollutes the stream.** IDE indexers, chat clients, video players keep repainting offscreen. Per-window capture treats this as activity and dilutes the real signal.
3. **Many off-screen pixmaps aren't real.** Minimized / occluded windows on Wayland and macOS frequently return a stale cached frame or a black surface. Storing that is worse than not storing it.
4. **Cost is an order of magnitude higher.** ~10 windows × 2s cadence × ~100KB WebP ≈ ~40GB/day. Monitor-only is ~12GB/day at one ~300KB frame. We're an append-only spool with long-term sinks (S3, backend) — per-window economics don't fit.
5. **Dedup gets harder, not easier.** `dhash` over a fixed canvas works. Per-window it breaks: window handles churn (open/close/workspace switches), small windows have weak hash discrimination, and occluded windows have *zero* visible delta — so they get force-flushed at `force_interval_secs` instead of skipped. The dedup signal inverts.

Per-window capture is the kind of choice that looks thorough but isn't — it's "capture everything xcap will give us," not a considered selection.

## Why the active window goes in the same envelope

- **Same physical event.** "Pixels at time T" and "what was focused at time T" are two attributes of one observation. Splitting them into two streams forces every consumer to re-join on timestamp, with the alignment slop that implies.
- **One blocking call.** `Monitor::all()` and `Window::all()` are both x11/Wayland round-trips and live in the same `spawn_blocking`. The natural synchrony is free; throwing it away to make two sources costs latency budget and adds a second dedup state machine.
- **Per-monitor attribution is exact.** The focused window's `current_monitor().id()` selects which frame it rides on. Multi-monitor users keep correct per-display context with no extra plumbing.

See `src/sources/screenshot.rs` — `active_window()` and the inline attachment inside `capture_tick`.

## Dedup interaction

`should_skip` now considers `(monitor_dhash, active_window_signature)` together. Signature is `(window_id, title)`; if focus moves to a different window — or even just a new title on the same window — the frame is kept even when pixels look unchanged. Without this we'd drop a real attention transition just because the screen contents happened to match the last frame.

`force_interval_secs` and the 100ms debounce are unchanged.

## When (and only when) to add a second track

If we ever need finer-grained focus history than the screenshot cadence allows, the right shape is a **separate `focus` source emitting metadata-only events** (no pixels): title / app / z-order / geometry, at whatever rate the platform's focus-change events fire. This complements the screenshot stream; it does not replace it, and it must not reintroduce per-window pixmaps.

A second metadata-only track we'd also accept later: a low-rate **window-list snapshot** ("what was open at all, not just focused") for richer LLM context — again, list only, no pixels.

## Anti-goals (call these out explicitly)

- **No per-window screenshots.** Not as an option, not behind a feature flag. If a use case appears, revisit this doc first.
- **No "capture everything, filter later."** Filtering at the sink doesn't recover bandwidth, disk, or attention budget already spent.
- **No splitting screenshot pixels and focus metadata across separate streams** under the screenshot cadence — they belong together.
