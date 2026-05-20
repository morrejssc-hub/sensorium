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

  // Collapse consecutive identical active-window entries (same app + title) to keep the lane readable.
  const activeDedup = [];
  for (const a of active) {
    const last = activeDedup[activeDedup.length - 1];
    if (last && last.app === a.app && last.title === a.title) continue;
    activeDedup.push(a);
  }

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

Object.assign(window, { APPS, loadEnvelopes });
