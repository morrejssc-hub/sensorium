// Sensorium — root app. Owns the tab shell (capture / reports / builder)
// and the hash-based router. Each tab is a self-contained component:
//
//   #/capture      → CaptureView (the existing envelope timeline)
//   #/reports      → ReportsView (list + brush range picker)
//   #/builder      → BuilderView (segment editor; needs a range)
//
// The builder is intentionally not navigable on its own — it's reached from
// reports via `onOpenBuilder({ rangeStartSec, rangeEndSec, seedNote, reportId })`.
// We hold that ephemeral state in the App and surface a tab for it once
// active so the user can swap back & forth without losing context.

const { useState: useStateA, useEffect: useEffectA, useMemo: useMemoA, useRef: useRefA, useCallback: useCallbackA } = React;

// ── tab routing ───────────────────────────────────────────────────────────
// The "timeline" tab is the SPA's main editing surface (segments + bands).
// `builder` lives in parallel and is only reachable from the reports view
// once a range has been brushed — see `builderActive` on the TopBar.
const TABS = [
  { id: "timeline", label: "timeline" },
  { id: "capture",  label: "capture" },
  { id: "reports",  label: "reports" },
];

function readHashTab() {
  const h = (window.location.hash || "").replace(/^#\/?/, "");
  if (h.startsWith("builder"))  return "builder";
  if (h.startsWith("reports"))  return "reports";
  if (h.startsWith("capture"))  return "capture";
  if (h.startsWith("timeline")) return "timeline";
  // First-time visit defaults to the timeline view — it's the canonical
  // "what happened" surface and matches docs/ui-sketch.html's framing.
  return "timeline";
}

// ── Top bar ──────────────────────────────────────────────────────────────────
const TopBar = ({ tab, setTab, builderActive }) => {
  return (
    <div style={{
      height: 56,
      borderBottom: "1px solid var(--line)",
      background: "var(--bg-2)",
      display: "flex",
      alignItems: "center",
      padding: "0 16px",
      gap: 16,
    }}>
      <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
        <div style={{
          width: 22, height: 22, borderRadius: 5,
          background: "radial-gradient(circle at 30% 30%, var(--accent), oklch(0.45 0.10 50))",
          boxShadow: "0 0 0 1px oklch(1 0 0 / 0.1), 0 4px 12px -4px var(--accent)",
        }} />
        <div style={{ fontWeight: 600, letterSpacing: "-0.01em" }}>sensorium</div>
        <div className="mono" style={{
          fontSize: 10, padding: "2px 6px",
          background: "var(--surface)",
          border: "1px solid var(--line)",
          borderRadius: 4,
          color: "var(--accent)",
          textTransform: "uppercase",
          letterSpacing: "0.06em",
        }}>
          {tab}
        </div>
      </div>

      <div style={{ display: "flex", gap: 4, padding: 4, background: "var(--surface)", border: "1px solid var(--line)", borderRadius: 7, marginLeft: 12 }}>
        {TABS.map((t) => (
          <button
            key={t.id}
            onClick={() => setTab(t.id)}
            style={{
              padding: "4px 12px", fontSize: 12,
              color: tab === t.id ? "var(--text)" : "var(--muted)",
              background: tab === t.id ? "var(--surface-2)" : "transparent",
              border: 0, borderRadius: 5,
              cursor: "pointer",
            }}
          >
            {t.label}
          </button>
        ))}
        {builderActive && (
          <button
            onClick={() => setTab("builder")}
            style={{
              padding: "4px 12px", fontSize: 12,
              color: tab === "builder" ? "var(--text)" : "var(--accent)",
              background: tab === "builder" ? "var(--surface-2)" : "transparent",
              border: 0, borderRadius: 5,
              cursor: "pointer",
            }}
            title="segment editor (active session)"
          >
            edit segments
          </button>
        )}
      </div>

      <div style={{ flex: 1 }} />
    </div>
  );
};

// ── Inspector overlay (for capture view — preserves the original behavior) ─
const Inspector = ({ shot, cluster, onClose, onPick }) => {
  useEffectA(() => {
    const f = (e) => { if (e.key === "Escape") onClose(); };
    window.addEventListener("keydown", f);
    return () => window.removeEventListener("keydown", f);
  }, [onClose]);

  if (!shot) return null;
  const app = APPS[shot.app] || { hue: 220, label: shot.app };

  return (
    <div
      onClick={onClose}
      style={{
        position: "fixed", inset: 0,
        background: "color-mix(in oklab, var(--bg) 80%, black)",
        backdropFilter: "blur(4px)",
        zIndex: 100,
        display: "flex", alignItems: "center", justifyContent: "center",
        padding: "60px 80px",
      }}
    >
      <div
        onClick={(e) => e.stopPropagation()}
        style={{
          width: "min(1100px, 100%)",
          background: "var(--surface)",
          border: "1px solid var(--line)",
          borderRadius: 12,
          boxShadow: "0 40px 80px -20px rgba(0,0,0,0.7)",
          overflow: "hidden",
          display: "flex", flexDirection: "column",
        }}
      >
        <div style={{
          padding: "14px 18px",
          borderBottom: "1px solid var(--line)",
          display: "flex", alignItems: "center", gap: 14,
          background: "var(--bg-2)",
        }}>
          <div style={{
            width: 28, height: 28, borderRadius: 6,
            background: `oklch(0.40 0.08 ${app.hue})`,
            color: `oklch(0.92 0.10 ${app.hue})`,
            display: "grid", placeItems: "center",
            fontFamily: "var(--mono)", fontWeight: 600, fontSize: 11,
          }}>
            {app.glyph}
          </div>
          <div style={{ flex: 1, minWidth: 0 }}>
            <div style={{ fontWeight: 500, fontSize: 14, whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis" }}>
              {shot.title}
            </div>
            <div className="mono" style={{ marginTop: 3, fontSize: 11, color: "var(--muted)" }}>
              {app.label} · {fmtDate(shot.ts)} {fmtClock(shot.ts)}
            </div>
          </div>
          <button onClick={onClose} style={{
            padding: "6px 12px",
            background: "var(--surface-2)",
            border: "1px solid var(--line)",
            borderRadius: 6,
            color: "var(--text-2)",
            fontSize: 12,
          }}>
            close <span className="mono" style={{ opacity: 0.6, marginLeft: 4 }}>esc</span>
          </button>
        </div>

        <div style={{ padding: 24, background: "var(--bg)", display: "flex", justifyContent: "center" }}>
          {shot.imgSrc ? (
            <img
              src={shot.imgSrc}
              alt={shot.title}
              style={{
                maxWidth: "100%", maxHeight: "70vh",
                objectFit: "contain", background: "#000",
                borderRadius: 6, boxShadow: "0 12px 32px -8px rgba(0,0,0,0.7)",
              }}
            />
          ) : (
            <Thumb shot={shot} w={920} h={540} />
          )}
        </div>

        <div style={{
          padding: "14px 18px", borderTop: "1px solid var(--line)",
          background: "var(--bg-2)",
          display: "flex", gap: 24, alignItems: "center", flexWrap: "wrap",
        }}>
          <Meta label="lane" value={shot.meta?.laneLabel || "—"} />
          <Meta label="captured" value={`${fmtDate(shot.ts)} ${fmtClock(shot.ts)}`} mono />
          {shot.meta?.note && <Meta label="note" value={shot.meta.note} />}
          <Meta label="app" value={shot.meta?.window?.app_name || app.label} />
          {shot.meta?.host && <Meta label="host" value={shot.meta.host} mono />}
          {shot.meta?.kind && <Meta label="kind" value={shot.meta.kind} mono />}
          {shot.meta?.monitor && (
            <Meta label="monitor" value={`${shot.meta.monitor.name} ${shot.meta.monitor.width}×${shot.meta.monitor.height}`} mono />
          )}
          {shot.meta?.blobPath && (
            <Meta label="blob" value={`${shot.meta.blobPath} · ${(shot.meta.blobSize ?? 0).toLocaleString()} B`} mono />
          )}
          {shot.meta?.eventId && <Meta label="event" value={shot.meta.eventId} mono />}
          {shot.meta?.sessionId && <Meta label="session" value={shot.meta.sessionId} mono />}
          <div style={{ flex: 1 }} />
          {cluster && cluster.items.length > 1 && (
            <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
              <div className="mono" style={{ fontSize: 10, color: "var(--muted)" }}>
                {cluster.items.length} in this group
              </div>
              <div style={{ display: "flex", gap: 4 }}>
                {cluster.items.map((s) => (
                  <button
                    key={s.id}
                    onClick={() => onPick(s, cluster)}
                    style={{
                      padding: 0, border: s.id === shot.id ? "2px solid var(--accent)" : "1px solid var(--line)",
                      borderRadius: 4,
                      background: "var(--surface)",
                      cursor: "pointer",
                    }}
                    title={`${fmtClock(s.ts)} — ${s.title}`}
                  >
                    <Thumb shot={s} w={64} h={40} compact />
                  </button>
                ))}
              </div>
            </div>
          )}
        </div>
      </div>
    </div>
  );
};

const Meta = ({ label, value, mono }) => (
  <div style={{ display: "flex", flexDirection: "column", lineHeight: 1.15 }}>
    <div style={{ fontSize: 10, color: "var(--muted)", textTransform: "uppercase", letterSpacing: "0.08em" }}>{label}</div>
    <div className={mono ? "mono" : ""} style={{ fontSize: 13, color: "var(--text)" }}>{value}</div>
  </div>
);

// ── Tweaks defaults (kept from original app) ─────────────────────────────────
const TWEAK_DEFAULTS = /*EDITMODE-BEGIN*/{
  "density": "comfortable",
  "showLeaders": true,
  "timeFormat": "date-clock",
  "playheadBpm": 0
}/*EDITMODE-END*/;

// ── Capture view: the original timeline experience, lifted out of App() ──
const CaptureView = () => {
  const [pps, setPps] = useStateA(1.2);
  const [viewStart, setViewStart] = useStateA(0);
  const [playhead, setPlayhead] = useStateA(0);
  const [picked, setPicked] = useStateA(null);
  const [t, setTweak] = useTweaks(TWEAK_DEFAULTS);

  const [tracks, setTracks] = useStateA([]);
  const [range, setRange] = useStateA({ start: 0, end: 60 });
  const [limit, setLimit] = useStateA(500);
  const [loading, setLoading] = useStateA(false);
  const [error, setError] = useStateA(null);
  const [lastLoaded, setLastLoaded] = useStateA(null);
  const initialFitRef = useRefA(false);

  const fitView = (r) => {
    const w = Math.max(window.innerWidth - 220, 400);
    const span = Math.max(r.end - r.start, 1);
    const next = clamp((w * 0.95) / span, MIN_PPS, MAX_PPS);
    setPps(next);
    setViewStart(r.start - Math.max(span * 0.02, 1));
    setPlayhead(r.end);
  };

  const load = useCallbackA(async () => {
    setLoading(true);
    setError(null);
    try {
      const { tracks: ts, range: r } = await loadEnvelopes(limit);
      setTracks(ts);
      setRange(r);
      window.RANGE = r;
      if (!initialFitRef.current) {
        fitView(r);
        initialFitRef.current = true;
      }
      setLastLoaded(Date.now());
    } catch (e) {
      setError(e.message || String(e));
    } finally {
      setLoading(false);
    }
  }, [limit]);

  useEffectA(() => { load(); }, [load]);

  useEffectA(() => {
    const handler = (e) => {
      if (picked) return;
      if (e.target && (e.target.tagName === "INPUT" || e.target.tagName === "TEXTAREA")) return;
      if (e.key === "ArrowLeft")  setPlayhead((p) => clamp(p - 5, range.start, range.end));
      if (e.key === "ArrowRight") setPlayhead((p) => clamp(p + 5, range.start, range.end));
      if (e.key === "+" || e.key === "=") setPps((p) => clamp(p * 1.4, MIN_PPS, MAX_PPS));
      if (e.key === "-")                  setPps((p) => clamp(p / 1.4, MIN_PPS, MAX_PPS));
      if (e.key === "0") fitView(range);
      if (e.key === "r" && !e.metaKey && !e.ctrlKey && e.target === document.body) load();
    };
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, [picked, range, load]);

  const onPick = (shot, cluster) => setPicked({ shot, cluster });
  const hasData = tracks.length > 0;

  return (
    <div style={{ flex: 1, display: "flex", flexDirection: "column", minHeight: 0 }}>
      {/* small sub-toolbar for the capture page only */}
      <div style={{
        height: 40, padding: "0 16px",
        display: "flex", alignItems: "center", gap: 10,
        background: "var(--bg-2)", borderBottom: "1px solid var(--line-soft)",
      }}>
        <span className="mono" style={{ fontSize: 10, color: "var(--muted)", textTransform: "uppercase", letterSpacing: "0.06em" }}>limit</span>
        <select
          value={limit}
          onChange={(e) => setLimit(parseInt(e.target.value, 10))}
          className="mono"
          style={{
            padding: "4px 8px",
            background: "var(--bg)",
            border: "1px solid var(--line)",
            borderRadius: 6,
            color: "var(--text-2)",
            fontSize: 11,
          }}
        >
          <option value="100">100</option>
          <option value="500">500</option>
          <option value="2000">2000</option>
          <option value="10000">10000</option>
        </select>
        <button
          onClick={load} disabled={loading}
          style={{
            padding: "4px 10px",
            background: "var(--surface)",
            border: "1px solid var(--line)",
            borderRadius: 6,
            color: "var(--text-2)",
            fontSize: 12,
            cursor: "pointer",
          }}
        >
          {loading ? "loading…" : "reload"}
        </button>
        {error ? (
          <span className="mono" title={error} style={{ fontSize: 10, color: "var(--danger)", maxWidth: 300, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
            {error}
          </span>
        ) : lastLoaded ? (
          <span className="mono" style={{ fontSize: 10, color: "var(--faint)" }}>{fmtClock(lastLoaded / 1000)}</span>
        ) : null}
        <div style={{ flex: 1 }} />
        <div className="mono" style={{ fontSize: 12, color: "var(--text-2)" }}>
          {fmtDate(playhead)} {fmtClock(playhead)} · {pps.toFixed(2)} px/s
        </div>
      </div>

      {hasData ? (
        <Timeline
          tracks={tracks}
          viewStart={viewStart} setViewStart={setViewStart}
          pps={pps} setPps={setPps}
          playhead={playhead} setPlayhead={setPlayhead}
          onPick={onPick}
          density={t.density}
          showLeaders={t.showLeaders}
          timeFormat={t.timeFormat}
          leftColumnWidth={200}
        />
      ) : (
        <div style={{
          flex: 1, display: "flex", alignItems: "center", justifyContent: "center",
          flexDirection: "column", gap: 10, color: "var(--muted)",
        }}>
          <div className="mono" style={{ fontSize: 12, color: error ? "var(--danger)" : "var(--muted)" }}>
            {loading ? "loading envelopes…" : error ? `error: ${error}` : "no envelopes yet"}
          </div>
          {!loading && (
            <button onClick={load} style={{
              padding: "6px 12px",
              background: "var(--surface)",
              border: "1px solid var(--line)",
              borderRadius: 6,
              color: "var(--text-2)",
              fontSize: 12,
              cursor: "pointer",
            }}>retry</button>
          )}
        </div>
      )}

      {/* hint strip */}
      <div style={{
        height: 28, borderTop: "1px solid var(--line)",
        background: "var(--bg-2)",
        display: "flex", alignItems: "center", padding: "0 16px",
        gap: 18, fontSize: 11, color: "var(--muted)",
      }}>
        <Hint k="drag" v="pan" />
        <Hint k="scroll" v="zoom" />
        <Hint k="⇧ scroll" v="pan" />
        <Hint k="click ruler" v="set playhead" />
        <Hint k="click thumb" v="open inspector" />
      </div>

      {picked && (
        <Inspector
          shot={picked.shot}
          cluster={picked.cluster}
          onClose={() => setPicked(null)}
          onPick={(s, c) => setPicked({ shot: s, cluster: c })}
        />
      )}
    </div>
  );
};

const Hint = ({ k, v }) => (
  <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
    <span className="mono" style={{
      padding: "1px 6px", borderRadius: 3,
      background: "var(--surface)", border: "1px solid var(--line)",
      color: "var(--text-2)", fontSize: 10,
    }}>{k}</span>
    <span>{v}</span>
  </div>
);

// ── App ──────────────────────────────────────────────────────────────────────
const App = () => {
  const [tab, setTabState] = useStateA(readHashTab);
  const [builderRange, setBuilderRange] = useStateA(null);
  const [toast, setToast] = useStateA(null);

  const setTab = (next) => {
    setTabState(next);
    window.location.hash = `#/${next}`;
  };

  useEffectA(() => {
    const onHash = () => setTabState(readHashTab());
    window.addEventListener("hashchange", onHash);
    return () => window.removeEventListener("hashchange", onHash);
  }, []);

  // Auto-dismiss toast.
  useEffectA(() => {
    if (!toast) return;
    const id = setTimeout(() => setToast(null), 3200);
    return () => clearTimeout(id);
  }, [toast]);

  const openBuilder = (range) => {
    setBuilderRange(range);
    setTab("builder");
  };

  const onReportCreated = (rep) => {
    setBuilderRange(null);
    setTab("reports");
    setToast(`report ${rep.id.slice(0, 8)} created · ${rep.segment_ids.length} segments`);
  };

  return (
    <div style={{ height: "100%", display: "flex", flexDirection: "column" }}>
      <TopBar tab={tab} setTab={setTab} builderActive={!!builderRange} />

      {tab === "timeline" && <TimelineView />}
      {tab === "capture" && <CaptureView />}
      {tab === "reports" && <ReportsView onOpenBuilder={openBuilder} />}
      {tab === "builder" && (
        builderRange
          ? <BuilderView
              range={builderRange}
              onBack={() => { setBuilderRange(null); setTab("reports"); }}
              onReportCreated={onReportCreated}
            />
          : (
            <div style={{ flex: 1, display: "grid", placeItems: "center", color: "var(--muted)" }} className="mono">
              no range picked — go to reports and brush a range first
            </div>
          )
      )}

      {toast && (
        <div style={{
          position: "fixed", bottom: 24, left: "50%", transform: "translateX(-50%)",
          background: "var(--surface)", border: "1px solid var(--accent)",
          borderRadius: 6, padding: "8px 16px",
          color: "var(--text)", fontSize: 12, fontFamily: "var(--mono)",
          boxShadow: "0 8px 20px -8px rgba(0,0,0,0.5)",
          zIndex: 200,
        }}>
          {toast}
        </div>
      )}
    </div>
  );
};

ReactDOM.createRoot(document.getElementById("root")).render(<App />);
