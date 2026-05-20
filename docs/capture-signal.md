# Capture signal — what the screenshot source records, and what it doesn't

This note pins down a design choice that is easy to drift on: **the screenshot source captures what the user actually sees, not the bag of all windows the compositor knows about.**

## The decision

Per tick, per monitor, the screenshot source emits **one** `screenshot.frame` envelope containing:

- the composited monitor image (WebP, content-addressed blob), and
- monitor metadata (id, name, geometry, scale factor).

It does **not** capture per-window pixmaps, even though `xcap::Window::all()` makes that trivial.

Focused-window metadata used to ride along inside `screenshot.frame`. As of the active-window split it lives in a separate `active_window` source — see "Why active_window is its own source" below.

## Why not per-window screenshots (the screenpipe-style approach)

1. **Signal vs. noise.** The user's attention boundary is the visible pixels on each monitor. An occluded window contributes nothing to "what was the user looking at." Recording it makes a downstream LLM think the user was looking at five things at once.
2. **Background churn pollutes the stream.** IDE indexers, chat clients, video players keep repainting offscreen. Per-window capture treats this as activity and dilutes the real signal.
3. **Many off-screen pixmaps aren't real.** Minimized / occluded windows on Wayland and macOS frequently return a stale cached frame or a black surface. Storing that is worse than not storing it.
4. **Cost is an order of magnitude higher.** ~10 windows × 2s cadence × ~100KB WebP ≈ ~40GB/day. Monitor-only is ~12GB/day at one ~300KB frame. We're an append-only spool with long-term sinks (S3, backend) — per-window economics don't fit.
5. **Dedup gets harder, not easier.** `dhash` over a fixed canvas works. Per-window it breaks: window handles churn (open/close/workspace switches), small windows have weak hash discrimination, and occluded windows have *zero* visible delta — so they get force-flushed at `force_interval_secs` instead of skipped. The dedup signal inverts.

Per-window capture is the kind of choice that looks thorough but isn't — it's "capture everything xcap will give us," not a considered selection.

## Why active_window is its own source

Earlier versions stapled focused-window metadata onto every `screenshot.frame`. That had two pleasant properties (one round-trip to the compositor, no time-join in the consumer) but three unpleasant ones we hit in practice:

1. **Focus changes faster than the shot cadence.** A 2 s tick collapses a flurry of alt-tabs into a single sample; the real transition history is lost.
2. **Dedup couples two unrelated signals.** Pixel dhash was OR'd with a `(window_id, title)` signature so that focus transitions wouldn't get skipped. That kept the frame, but also re-triggered on title-only churn (browser tabs, terminal prompts, TUI spinners) and bloated the screenshot stream with bytes that hadn't actually changed.
3. **Some focus events have no pixels worth keeping.** Switching from "VSCode" to "Spotify" matters even if the screenshot dhash says nothing changed.

The current shape:

- `active_window` is a separate source polling at ~500 ms.
- It emits only when **focus identity** changes — `(id, pid, app_name, monitor_id)`. Title and geometry diffs are deliberately ignored; that noise belongs in dedicated tooling (browser extension, terminal log), not here.
- A `min_hold_ms` dwell-time gate filters transient focus flicker, and `exclude_self` / `exclude_exes` strip events from sensoriumd's own UI (the quickcapture popup) and third-party overlays.
- The current title and geometry are still recorded inside the envelope payload as context, just not as triggers.
- **Each committed `active_window.changed` envelope carries a WebP of *only* the focused window's pixels** (see "Focused-window pixels on changed events" below). This is event-driven, not periodic, and is the OCR-friendly counterpart to the monitor stream.

The screenshot source no longer references `active_window` state at all. Its dedup is the original `(monitor_dhash + force_interval_secs)`. Consumers that want the joined view do it by time, in the viewer / backend, where it belongs.

## Focused-window pixels on changed events

A focus change is sparse (a few dozen to a few hundred per day after `min_hold_ms`), high-signal (the user just deliberately switched their attention), and tightly bounded (one window, not a desktop). So `active_window.changed` envelopes attach a WebP of the focused window's pixels to give downstream OCR / VLM a clean target.

This is *not* a violation of the "no per-window screenshots" anti-goal below — that rule is about **enumerating every window xcap can see** on a periodic cadence. Focused-window-on-focus-change is a different shape:

- One window, not many: no occluded / background / minimized churn.
- Event-driven, not periodic: dozens of frames/day, not thousands; no "the IDE indexer keeps repainting" pollution.
- Cost is ~5–30 MB/day, vs. ~40 GB/day for the rejected per-window-everything design.
- Self-exclude already filters out sensoriumd's own windows, so the focused-window image is never of our own UI.
- It's orthogonal to the monitor stream — the monitor screenshots remain the "what was visible on screen" ground truth; the focused-window image is the "what was the user attending to" semantic layer.

Configured via `[sources.active_window]`:

```toml
capture_pixels = true   # default; set false to keep envelopes metadata-only
webp_quality   = 80.0
```

If xcap can't capture the window (Wayland session restrictions, window vanished between probe and capture), the envelope still emits — just without a `blob_refs` entry. Pixels are best-effort; the focus event itself is the load-bearing signal.

## Quickcapture: the third source

`quickcapture` is GUI-triggered, not periodic. The desktop shell owns a global hotkey, reads the clipboard for an image (or asks the daemon for a fresh full-screen shot), and POSTs to `/capture` with an optional note. The daemon writes one `quickcapture.shot` envelope per resulting image, plus an optional `quickcapture.note` if the user only typed text. This source exists because the periodic stream is unbiased ("what was on screen") but the user sometimes wants to flag *this moment, this thing* — a signal type the dedup heuristic would actively erase if we tried to fold it into the screenshot source.

## When (and only when) to add yet another track

If we ever need richer focus history than the active-window source provides — z-order, the full window list, geometry over time — the right shape is **another metadata-only source** at its own cadence (no pixels). Same principle as the active-window split: each source owns one signal, dedup independently, time-join in the consumer.

## Anti-goals (call these out explicitly)

- **No enumeration-based per-window screenshots.** Walking `xcap::Window::all()` on a tick and capturing each one is the rejected shape — see "Why not per-window screenshots" above. The focused-window image rides on a focus-change event for exactly one window; that's a different design and not what this rule forbids.
- **No "capture everything, filter later."** Filtering at the sink doesn't recover bandwidth, disk, or attention budget already spent.
- **No re-coupling focus metadata into `screenshot.frame`.** The split is the whole point — going back would reintroduce the dedup mess and the slow-cadence focus blind spot.
