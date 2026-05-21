// Fetch envelopes from /api/envelopes and turn them into the shape Timeline expects.
// Exposes window.APPS (auto-populating palette), window.loadEnvelopes(limit) -> {tracks, range}.

const APP_PALETTE = {};

const hashHue = (s) => {
  let h = 2166136261;
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return ((h >>> 0) % 360);
};

const glyphFor = (s) => {
  if (!s) return "·";
  const parts = s.split(/[\s_\-./]+/).filter(Boolean);
  if (parts.length === 0) return s.slice(0, 2).toUpperCase();
  return parts.slice(0, 3).map((p) => p[0]).join("").toUpperCase();
};

const ensureApp = (key, label) => {
  if (!APP_PALETTE[key]) {
    APP_PALETTE[key] = { hue: hashHue(key), label: label || key, glyph: glyphFor(label || key) };
  }
  return APP_PALETTE[key];
};

// Proxy so Thumb's `APPS[shot.app]` lookup auto-creates a palette entry on demand.
const APPS = new Proxy(APP_PALETTE, {
  get(target, key) {
    if (typeof key !== "string") return target[key];
    return ensureApp(key, key);
  },
});

async function loadEnvelopes(limit = 500) {
  const res = await fetch(`/api/envelopes?limit=${limit}`);
  if (!res.ok) throw new Error(`${res.status} ${res.statusText}`);
  const items = await res.json();
  return buildTracks(items);
}

function buildTracks(items) {
  // API returns desc by occurred_at; timeline math wants ascending.
  const sorted = [...items].sort((a, b) => a.occurred_at.localeCompare(b.occurred_at));

  const monitorMap = new Map(); // name -> { id, label, sub, shots: [] }
  const shotsForLatestImg = []; // ascending ts → used to back-fill active-window thumbnails
  const active = [];
  const quick = []; // quickcapture (shot + note)
  let minTs = Infinity;
  let maxTs = -Infinity;

  for (const env of sorted) {
    const ts = Date.parse(env.occurred_at) / 1000;
    if (!Number.isFinite(ts)) continue;
    minTs = Math.min(minTs, ts);
    maxTs = Math.max(maxTs, ts);

    const blob = env.blobs && env.blobs[0];
    const monitor = env.payload && env.payload.monitor;

    // Route by source: only `screenshot` envelopes populate monitor lanes,
    // even though `quickcapture.shot` also carries a monitor in its payload.
    if (env.source === "screenshot" && monitor && blob) {
      const name = monitor.name || "monitor";
      const x = monitor.x ?? 0;
      const y = monitor.y ?? 0;
      const key = `${name}@${x},${y}`;
      const appKey = `monitor:${key}`;
      ensureApp(appKey, name);
      if (!monitorMap.has(key)) {
        const dims = monitor.width && monitor.height ? `${monitor.width}×${monitor.height}` : "monitor";
        monitorMap.set(key, {
          id: `monitor:${key}`,
          label: name,
          sub: `${dims} @ ${x},${y}`,
          shots: [],
        });
      }
      const imgSrc = `/blobs/${blob.path}`;
      monitorMap.get(key).shots.push({
        id: env.event_id,
        ts,
        app: appKey,
        title: name,
        imgSrc,
        meta: {
          source: env.source,
          kind: env.kind,
          host: env.host,
          sessionId: env.session_id,
          monitor,
          blobPath: blob.path,
          blobSize: blob.size,
          blobMime: blob.mime,
          eventId: env.event_id,
          occurredAt: env.occurred_at,
          laneLabel: `${name} @ ${x},${y}`,
        },
      });
      shotsForLatestImg.push({ ts, monitorId: monitor.id, imgSrc });
    }

    if (env.kind === "active_window.changed" && env.payload && env.payload.window) {
      const win = env.payload.window;
      const appName = win.app_name || "unknown";
      ensureApp(appName, appName);
      active.push({
        id: `${env.event_id}:win`,
        ts,
        app: appName,
        title: win.title || appName,
        meta: {
          source: env.source,
          kind: env.kind,
          host: env.host,
          sessionId: env.session_id,
          window: win,
          eventId: env.event_id,
          occurredAt: env.occurred_at,
          laneLabel: "active window",
          monitorId: win.monitor_id ?? null,
        },
      });
    } else if (env.source === "quickcapture" && env.kind === "quickcapture.shot") {
      const appKey = "quickcapture";
      ensureApp(appKey, "quickcapture");
      const note = env.payload && typeof env.payload.note === "string" ? env.payload.note : null;
      const mon = monitor || {};
      const monLabel = mon.name ? ` · ${mon.name}` : "";
      quick.push({
        id: env.event_id,
        ts,
        app: appKey,
        title: note ? `shot${monLabel} — ${note}` : `shot${monLabel}`,
        imgSrc: blob ? `/blobs/${blob.path}` : undefined,
        note,
        meta: {
          source: env.source,
          kind: env.kind,
          host: env.host,
          sessionId: env.session_id,
          monitor: mon,
          blobPath: blob ? blob.path : undefined,
          blobSize: blob ? blob.size : undefined,
          blobMime: blob ? blob.mime : undefined,
          eventId: env.event_id,
          occurredAt: env.occurred_at,
          laneLabel: "quickcapture",
          note,
        },
      });
    } else if (env.source === "quickcapture" && env.kind === "quickcapture.note") {
      const appKey = "quickcapture";
      ensureApp(appKey, "quickcapture");
      const text = (env.payload && env.payload.text) || "";
      quick.push({
        id: env.event_id,
        ts,
        app: appKey,
        title: "note",
        note: text,
        meta: {
          source: env.source,
          kind: env.kind,
          host: env.host,
          sessionId: env.session_id,
          eventId: env.event_id,
          occurredAt: env.occurred_at,
          laneLabel: "quickcapture",
          note: text,
        },
      });
    } else if (env.kind === "active_window.lost") {
      active.push({
        id: `${env.event_id}:lost`,
        ts,
        app: "unknown",
        title: "(no focus)",
        meta: {
          source: env.source,
          kind: env.kind,
          host: env.host,
          sessionId: env.session_id,
          eventId: env.event_id,
          occurredAt: env.occurred_at,
          laneLabel: "active window",
        },
      });
    }
  }

  // Back-fill each active-window entry with the nearest preceding screenshot
  // on the same monitor (or any monitor as a fallback), so the lane shows real
  // pixels instead of a placeholder thumbnail. Shots are already in ascending ts.
  const lastShotByMonitor = new Map();
  let lastShotAny = null;
  let shotCursor = 0;
  for (const a of active) {
    while (shotCursor < shotsForLatestImg.length && shotsForLatestImg[shotCursor].ts <= a.ts) {
      const s = shotsForLatestImg[shotCursor++];
      lastShotByMonitor.set(s.monitorId, s);
      lastShotAny = s;
    }
    const preferred = a.meta.monitorId != null ? lastShotByMonitor.get(a.meta.monitorId) : null;
    const pick = preferred || lastShotAny;
    if (pick) a.imgSrc = pick.imgSrc;
  }

  // The source emits only on focus-identity changes (title/geometry churn is
  // ignored upstream), so no extra dedup is needed here.
  const activeDedup = active;

  const tracks = [];
  // Order lanes by physical position (top-to-bottom, then left-to-right) so the
  // top-leftmost display sits at the top — mirrors how the user sees them.
  const posOf = (m) => {
    const s = m.shots[0]?.meta?.monitor;
    return [s?.y ?? 0, s?.x ?? 0, m.label];
  };
  for (const m of [...monitorMap.values()].sort((a, b) => {
    const [ay, ax, al] = posOf(a);
    const [by, bx, bl] = posOf(b);
    return ay - by || ax - bx || al.localeCompare(bl);
  })) {
    tracks.push(m);
  }
  if (activeDedup.length) {
    tracks.push({
      id: "active",
      label: "active window",
      sub: "frontmost",
      shots: activeDedup,
    });
  }
  if (quick.length) {
    tracks.push({
      id: "quickcapture",
      label: "quickcapture",
      sub: "shots & notes",
      shots: quick,
    });
  }

  if (!Number.isFinite(minTs)) {
    const now = Date.now() / 1000;
    minTs = now - 60;
    maxTs = now;
  }
  const span = Math.max(maxTs - minTs, 1);
  const pad = Math.max(span * 0.02, 1);
  const range = { start: minTs - pad, end: maxTs + pad };
  return { tracks, range };
}

// ── process API (segments + reports) ────────────────────────────────────────
// The viewer is a single-page client of `process.sqlite`. Writes always go
// through the daemon — these helpers post JSON and expect EditResponse /
// SegmentRow / ReportRow shapes from src/viewer/mod.rs.

const HTTP_ACCEPT_JSON = { "accept": "application/json" };
const HTTP_JSON = { "accept": "application/json", "content-type": "application/json" };

async function jsonOrThrow(res) {
  if (!res.ok) {
    const body = await res.text().catch(() => "");
    throw new Error(`${res.status} ${res.statusText}${body ? `: ${body}` : ""}`);
  }
  return res.json();
}

// Segments use Unix-millis timestamps over the wire; the rest of the SPA
// works in Unix-seconds (matches Envelope timestamps). These helpers keep
// the conversion in one place so callers don't have to remember.
const tsToMs = (sec) => Math.round(sec * 1000);
const tsFromMs = (ms) => ms / 1000;

function segmentForUi(seg) {
  // Mirror the SegmentRow shape but project times into seconds for ergonomic
  // math against viewStart/pps. Keep the raw values around in `_raw` so edit
  // calls can echo back the original millis if needed.
  return {
    ...seg,
    start_sec: tsFromMs(seg.start_ts),
    end_sec: seg.end_ts == null ? null : tsFromMs(seg.end_ts),
  };
}

async function loadSegments({ from, to, includeSuspended = false } = {}) {
  const qs = new URLSearchParams();
  if (from != null) qs.set("from", String(tsToMs(from)));
  if (to != null) qs.set("to", String(tsToMs(to)));
  if (includeSuspended) qs.set("include_suspended", "true");
  const res = await fetch(`/api/segments?${qs.toString()}`, { headers: HTTP_ACCEPT_JSON });
  const items = await jsonOrThrow(res);
  return items.map(segmentForUi);
}

async function runSegmenter() {
  const res = await fetch(`/api/segments/run`, { method: "POST", headers: HTTP_ACCEPT_JSON });
  return jsonOrThrow(res);
}

async function splitSegment(id, atSec) {
  const res = await fetch(`/api/segments/${encodeURIComponent(id)}/split`, {
    method: "POST", headers: HTTP_JSON,
    body: JSON.stringify({ at_ts: tsToMs(atSec) }),
  });
  return jsonOrThrow(res);
}

async function mergeSegments(ids) {
  const res = await fetch(`/api/segments/merge`, {
    method: "POST", headers: HTTP_JSON,
    body: JSON.stringify({ ids }),
  });
  return jsonOrThrow(res);
}

async function moveSegmentBoundary(left, right, atSec) {
  const res = await fetch(`/api/segments/move-boundary`, {
    method: "POST", headers: HTTP_JSON,
    body: JSON.stringify({ left, right, new_boundary_ts: tsToMs(atSec) }),
  });
  return jsonOrThrow(res);
}

async function relabelSegment(id, hint) {
  const res = await fetch(`/api/segments/${encodeURIComponent(id)}/relabel`, {
    method: "POST", headers: HTTP_JSON,
    body: JSON.stringify({ hint: hint || null }),
  });
  return jsonOrThrow(res);
}

async function suspendSegment(id) {
  const res = await fetch(`/api/segments/${encodeURIComponent(id)}/suspend`, {
    method: "POST", headers: HTTP_ACCEPT_JSON,
  });
  return jsonOrThrow(res);
}

// ── timeline view helpers ───────────────────────────────────────────────
// These wrap a few extra read/write surfaces the SPA timeline view needs.
// `fetchSegmentDetail` + `loadSegmentEnvelopes` + `fetchAfk` are read-only
// and back the side panel / AFK band. `patchUserDescription` and
// `redescribeSegment` are write-side helpers that the timeline view calls;
// they POST/PATCH to endpoints that may not be wired yet — the helpers
// surface the resulting HTTP error so the panel can show a friendly
// message instead of silently dropping the click.

/// Fetch an enriched segment view. Falls back to the basic SegmentRow if the
/// server responds without the enrichment fields (the current build returns
/// just SegmentRow; a follow-up will add `envelopes`, `representative_blob`,
/// `ai_description`).
async function fetchSegmentDetail(id) {
  const res = await fetch(`/api/segments/${encodeURIComponent(id)}`, { headers: HTTP_ACCEPT_JSON });
  const seg = await jsonOrThrow(res);
  return {
    ...seg,
    ...segmentForUi(seg),
    // Future-proof: if the server adds these fields they pass through.
    ai_description: seg.ai_description ?? null,
    user_description: seg.user_description ?? null,
    envelopes: seg.envelopes ?? null,
    representative_blob: seg.representative_blob ?? null,
  };
}

/// Convenience: the envelopes for one segment. Mirrors `/api/envelopes`'s
/// shape, but filtered server-side to the segment's [start_ts, end_ts]
/// window so the SPA doesn't have to fetch the whole event log.
async function loadSegmentEnvelopes(id) {
  const res = await fetch(`/api/segments/${encodeURIComponent(id)}/envelopes`, { headers: HTTP_ACCEPT_JSON });
  return jsonOrThrow(res);
}

/// AFK intervals between `[fromSec, toSec]` (seconds). Returns rows with
/// ms-resolution `start_ms` / `end_ms` fields so the timeline can do its
/// own ms→pixel math without a second conversion.
async function fetchAfk(fromSec, toSec) {
  const qs = new URLSearchParams();
  if (fromSec != null) qs.set("from", String(tsToMs(fromSec)));
  if (toSec   != null) qs.set("to",   String(tsToMs(toSec)));
  const res = await fetch(`/api/afk?${qs.toString()}`, { headers: HTTP_ACCEPT_JSON });
  return jsonOrThrow(res);
}

/// Write the segment's `user_description` field. Promotes auto → user on
/// the backend. The route isn't in the current build — when called against
/// a missing route the helper throws `404`; the side panel catches and
/// shows a friendly message.
async function patchUserDescription(id, text) {
  const res = await fetch(`/api/segments/${encodeURIComponent(id)}`, {
    method: "PATCH", headers: HTTP_JSON,
    body: JSON.stringify({ user_description: text }),
  });
  return jsonOrThrow(res);
}

/// Queue a VLM re-describe for the segment. Returns `{ status }` where
/// status is `"queued"` or `"vlm_disabled"`. As with `patchUserDescription`,
/// the endpoint isn't wired in the current build; the helper surfaces a
/// 404 so the panel can show "(not implemented)".
async function redescribeSegment(id) {
  const res = await fetch(`/api/segments/${encodeURIComponent(id)}/redescribe`, {
    method: "POST", headers: HTTP_ACCEPT_JSON,
  });
  return jsonOrThrow(res);
}

async function loadReports({ includeStale = false } = {}) {
  const qs = new URLSearchParams();
  if (includeStale) qs.set("include_stale", "true");
  const res = await fetch(`/api/reports?${qs.toString()}`, { headers: HTTP_ACCEPT_JSON });
  return jsonOrThrow(res);
}

async function getReport(id) {
  const res = await fetch(`/api/reports/${encodeURIComponent(id)}`, { headers: HTTP_ACCEPT_JSON });
  return jsonOrThrow(res);
}

async function createReport({ rangeStartSec, rangeEndSec, segmentIds = null, bodyMd = null }) {
  const res = await fetch(`/api/reports`, {
    method: "POST", headers: HTTP_JSON,
    body: JSON.stringify({
      range_start: tsToMs(rangeStartSec),
      range_end: tsToMs(rangeEndSec),
      segment_ids: segmentIds,
      body_md: bodyMd,
    }),
  });
  return jsonOrThrow(res);
}

Object.assign(window, {
  APPS, loadEnvelopes,
  loadSegments, runSegmenter,
  splitSegment, mergeSegments, moveSegmentBoundary, relabelSegment, suspendSegment,
  loadReports, getReport, createReport,
  // timeline view helpers
  fetchSegmentDetail, loadSegmentEnvelopes, fetchAfk,
  patchUserDescription, redescribeSegment,
});
