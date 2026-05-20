// BuilderView — segment editor. Reuses the envelope Timeline (capture page's
// engine) as the visual ground truth and overlays SegmentOverlay on top.
// Single-writer constraint: every edit goes through the /api/segments/*
// POSTs; the UI never mutates state locally except to update its cached
// segment list after the response.
//
// Steps (from docs/ui-sketch.html ③):
//   1. range picked on the reports page (handed in via `range`)
//   2. edit (split / merge / move-boundary / relabel / suspend)
//   3. generate report → POST /api/reports → bounce back to the reports view
//
// The Timeline component owns its own viewStart/pps state so envelopes and
// segments share the same time math automatically — we just project segment
// timestamps through the same xOf(sec) formula in SegmentOverlay.

const { useState: _bUseState, useEffect: _bUseEffect, useMemo: _bUseMemo, useRef: _bUseRef, useCallback: _bUseCallback } = React;

function fmtClockLocal(sec) {
  const d = new Date(sec * 1000);
  const p = (n) => String(n).padStart(2, "0");
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}

function durFmt(sec) {
  const s = Math.max(Math.round(sec), 0);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  if (h > 0) return `${h}h ${m}m`;
  return `${m}m`;
}

const BuilderView = ({ range, onBack, onReportCreated }) => {
  const [tracks, setTracks] = useState([]);
  const [envRange, setEnvRange] = useState({ start: range.rangeStartSec, end: range.rangeEndSec });
  const [segments, setSegments] = useState([]);
  const [includeSuspended, setIncludeSuspended] = useState(false);

  const [selectedId, setSelectedId] = useState(null);
  const [multiSelect, setMultiSelect] = useState([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState(null);
  const [dirty, setDirty] = useState(false);

  // Timeline view state — kept here so the builder can drive "fit range".
  const [pps, setPps] = useState(2.0);
  const [viewStart, setViewStart] = useState(range.rangeStartSec);
  const [playhead, setPlayhead] = useState(range.rangeStartSec);
  const [t, setTweak] = useTweaks({ density: "compact", showLeaders: true, timeFormat: "clock-only", playheadBpm: 0 });

  const fitView = useCallback(() => {
    const w = Math.max(window.innerWidth - 220 - 320, 400);
    const span = Math.max(range.rangeEndSec - range.rangeStartSec, 1);
    const nextPps = clamp((w * 0.95) / span, MIN_PPS, MAX_PPS);
    setPps(nextPps);
    setViewStart(range.rangeStartSec - Math.max(span * 0.02, 1));
    setPlayhead(range.rangeStartSec);
  }, [range.rangeStartSec, range.rangeEndSec]);

  const reload = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const { tracks: ts, range: r } = await loadEnvelopes(2000);
      setTracks(ts);
      setEnvRange(r);
      window.RANGE = r;
      const segs = await loadSegments({
        from: range.rangeStartSec,
        to: range.rangeEndSec,
        includeSuspended,
      });
      setSegments(segs);
    } catch (e) {
      setError(e.message || String(e));
    } finally {
      setLoading(false);
    }
  }, [range.rangeStartSec, range.rangeEndSec, includeSuspended]);

  useEffect(() => { reload(); }, [reload]);
  useEffect(() => { fitView(); }, [fitView]);

  const selected = useMemo(
    () => segments.find((s) => s.id === selectedId) || null,
    [segments, selectedId]
  );

  // Edit ops — each call hits the server and then refetches segments. We
  // don't try to patch state locally: server replies with EditResponse but
  // the active list (and stale-report propagation) is easier to get right
  // by reloading the small list. Range is bounded; this is cheap.

  const refreshSegs = useCallback(async () => {
    const segs = await loadSegments({
      from: range.rangeStartSec,
      to: range.rangeEndSec,
      includeSuspended,
    });
    setSegments(segs);
    setDirty(true);
  }, [range.rangeStartSec, range.rangeEndSec, includeSuspended]);

  const doRunSegmenter = async () => {
    setLoading(true); setError(null);
    try {
      await runSegmenter();
      await refreshSegs();
    } catch (e) { setError(e.message || String(e)); }
    finally { setLoading(false); }
  };

  const doSplitAtPlayhead = async () => {
    if (!selected) return;
    setError(null);
    try {
      await splitSegment(selected.id, playhead);
      await refreshSegs();
      setSelectedId(null);
    } catch (e) { setError(e.message || String(e)); }
  };

  const doMergeSelected = async () => {
    if (multiSelect.length < 2) {
      setError("merge needs at least 2 segments — shift-click in the timeline first");
      return;
    }
    setError(null);
    try {
      await mergeSegments(multiSelect);
      await refreshSegs();
      setMultiSelect([]);
      setSelectedId(null);
    } catch (e) { setError(e.message || String(e)); }
  };

  const doMoveBoundary = async (leftId, rightId, atSec) => {
    setError(null);
    try {
      await moveSegmentBoundary(leftId, rightId, atSec);
      await refreshSegs();
    } catch (e) { setError(e.message || String(e)); }
  };

  const doRelabel = async () => {
    if (!selected) return;
    const next = window.prompt("New label", selected.hint || "");
    if (next == null) return;
    setError(null);
    try {
      await relabelSegment(selected.id, next.trim());
      await refreshSegs();
    } catch (e) { setError(e.message || String(e)); }
  };

  const doSuspend = async () => {
    if (!selected) return;
    if (!window.confirm(`Suspend segment ${selected.id.slice(0, 8)}?`)) return;
    setError(null);
    try {
      await suspendSegment(selected.id);
      await refreshSegs();
      setSelectedId(null);
    } catch (e) { setError(e.message || String(e)); }
  };

  const doGenerateReport = async () => {
    setError(null);
    try {
      const r = await createReport({
        rangeStartSec: range.rangeStartSec,
        rangeEndSec: range.rangeEndSec,
        bodyMd: range.seedNote ? `# ${range.seedNote}\n` : null,
      });
      onReportCreated && onReportCreated(r);
    } catch (e) { setError(e.message || String(e)); }
  };

  const onSegmentClick = (seg, e) => {
    // SegmentOverlay forwards the React click event so we can read shiftKey
    // portably — `window.event` is a non-standard global that isn't exposed
    // in every webview (notably some Tauri builds), and reading it there
    // silently disables multi-select.
    if (e && e.shiftKey) {
      setMultiSelect((cur) => cur.includes(seg.id) ? cur.filter((x) => x !== seg.id) : [...cur, seg.id]);
    } else {
      setMultiSelect([seg.id]);
    }
    setSelectedId(seg.id);
  };

  // keyboard shortcuts
  useEffect(() => {
    const f = (e) => {
      if (e.target.tagName === "INPUT" || e.target.tagName === "TEXTAREA") return;
      if (e.key === "s" || e.key === "S") doSplitAtPlayhead();
      if (e.key === "m" || e.key === "M") doMergeSelected();
      if (e.key === "r" || e.key === "R") doRelabel();
      if (e.key === "Delete" || e.key === "Backspace") doSuspend();
    };
    window.addEventListener("keydown", f);
    return () => window.removeEventListener("keydown", f);
  // eslint-disable-next-line
  }, [selected, multiSelect, playhead]);

  const userCount = segments.filter((s) => s.origin === "user" && s.status === "active").length;
  const susCount = segments.filter((s) => s.status === "suspended").length;

  return (
    <div style={{ flex: 1, display: "flex", flexDirection: "column", minHeight: 0 }}>
      {/* step strip */}
      <div style={stepBar}>
        <Step n={1} label="pick range" done />
        <Arrow />
        <Step n={2} label="edit segments" on />
        <Arrow />
        <Step n={3} label="generate report" />
        <div style={{ flex: 1 }} />
        <div style={rangeReadout}>
          range&nbsp;
          <span style={{ color: "var(--accent)" }}>
            {fmtClockLocal(range.rangeStartSec)} → {fmtClockLocal(range.rangeEndSec)}
          </span>
          &nbsp;·&nbsp;{durFmt(range.rangeEndSec - range.rangeStartSec)}&nbsp;·&nbsp;
          <b style={{ color: "var(--text)" }}>{segments.filter((s) => s.status === "active").length} segments</b>
        </div>
      </div>

      {/* body: timeline + sidebar */}
      <div style={{ flex: 1, display: "grid", gridTemplateColumns: "1fr 320px", minHeight: 0 }}>
        <div style={{ position: "relative", display: "flex", flexDirection: "column", minHeight: 0 }}>
          {/* secondary toolbar */}
          <div style={subBar}>
            <button style={btn} onClick={onBack}>← back</button>
            <button style={btn} onClick={doRunSegmenter} disabled={loading}>↻ rerun segmenter</button>
            <label style={{ display: "flex", alignItems: "center", gap: 6, fontSize: 11, color: "var(--text-2)" }}>
              <input
                type="checkbox"
                checked={includeSuspended}
                onChange={(e) => setIncludeSuspended(e.target.checked)}
              />
              show suspended
            </label>
            {error && (
              <span className="mono" style={{ marginLeft: "auto", color: "var(--danger)", fontSize: 11, maxWidth: 360, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }} title={error}>
                {error}
              </span>
            )}
          </div>

          <BuilderTimeline
            tracks={tracks}
            segments={segments}
            range={range}
            envRange={envRange}
            viewStart={viewStart} setViewStart={setViewStart}
            pps={pps} setPps={setPps}
            playhead={playhead} setPlayhead={setPlayhead}
            selectedId={selectedId}
            onSelectSegment={onSegmentClick}
            onMoveBoundary={doMoveBoundary}
            density={t.density}
            showLeaders={t.showLeaders}
            timeFormat={t.timeFormat}
          />

          {/* footer */}
          <div style={footerBar}>
            <div style={{ color: "var(--muted)", fontSize: 12, marginRight: "auto" }}>
              <b style={{ color: "var(--text)" }}>{segments.filter((s) => s.status === "active").length} segments</b>
              {" "}in range · {userCount} user-edited · {susCount} suspended
              {dirty && <span style={{ color: "var(--accent-2)", marginLeft: 12 }}>· unsaved edits</span>}
            </div>
            <button style={btn} onClick={onBack}>discard & exit</button>
            <button
              onClick={doGenerateReport}
              style={{ ...btn, background: "var(--accent)", color: "oklch(0.18 0.02 50)", border: "1px solid var(--accent)", fontWeight: 500 }}
            >
              generate report →
            </button>
          </div>
        </div>

        <Inspector
          selected={selected}
          multiSelect={multiSelect}
          onSplit={doSplitAtPlayhead}
          onMerge={doMergeSelected}
          onRelabel={doRelabel}
          onSuspend={doSuspend}
          playhead={playhead}
        />
      </div>
    </div>
  );
};

// Wrap the existing Timeline + drop a SegmentOverlay over its track area.
// We give the overlay its own width tracking via ResizeObserver so it stays
// pixel-aligned with the timeline's right pane.
const BuilderTimeline = ({
  tracks, segments, range, envRange,
  viewStart, setViewStart, pps, setPps, playhead, setPlayhead,
  selectedId, onSelectSegment, onMoveBoundary,
  density, showLeaders, timeFormat,
}) => {
  const wrapRef = useRef(null);
  const [trackWidth, setTrackWidth] = useState(800);

  useLayoutEffect(() => {
    if (!wrapRef.current) return;
    const ro = new ResizeObserver(([e]) => {
      // The actual track area sits to the right of the 200px source column.
      setTrackWidth(Math.max(e.contentRect.width - 200, 100));
    });
    ro.observe(wrapRef.current);
    return () => ro.disconnect();
  }, []);

  // Active-only segments by default; the toggle widens the query but the
  // overlay still draws what it gets.
  const visibleSegs = useMemo(
    () => (segments || []).filter((s) => s.status === "active" || s.status === "suspended"),
    [segments]
  );

  return (
    <div ref={wrapRef} style={{ flex: 1, position: "relative", minHeight: 0, display: "flex", flexDirection: "column" }}>
      {tracks.length > 0 ? (
        <>
          <Timeline
            tracks={tracks}
            viewStart={viewStart} setViewStart={setViewStart}
            pps={pps} setPps={setPps}
            playhead={playhead} setPlayhead={setPlayhead}
            onPick={() => { /* segment overlay handles picks here */ }}
            density={density}
            showLeaders={showLeaders}
            timeFormat={timeFormat}
            leftColumnWidth={200}
          />
          {/* overlay positioned over the right pane (= everything to the right of
              the 200px source column, below the 56px ruler). */}
          <div style={{
            position: "absolute",
            left: 200, right: 0,
            top: 56,    // below ruler
            bottom: 0,
            pointerEvents: "none",
          }}>
            <SegmentOverlay
              segments={visibleSegs}
              viewStart={viewStart}
              pps={pps}
              width={trackWidth}
              selectedId={selectedId}
              onSelectSegment={onSelectSegment}
              onMoveBoundary={onMoveBoundary}
              rangeStart={range.rangeStartSec}
              rangeEnd={range.rangeEndSec}
            />
          </div>
        </>
      ) : (
        <div style={{ flex: 1, display: "grid", placeItems: "center", color: "var(--muted)" }} className="mono">
          loading envelopes…
        </div>
      )}
    </div>
  );
};

const Inspector = ({ selected, multiSelect, onSplit, onMerge, onRelabel, onSuspend, playhead }) => {
  return (
    <aside style={{
      borderLeft: "1px solid var(--line)",
      background: "var(--bg-2)",
      display: "flex", flexDirection: "column",
      minHeight: 0,
    }}>
      <header style={{ padding: "14px 16px", borderBottom: "1px solid var(--line)" }}>
        <div className="mono" style={{ fontSize: 10, color: "var(--muted)", textTransform: "uppercase", letterSpacing: "0.12em" }}>
          {selected ? "selected segment" : multiSelect.length > 1 ? `${multiSelect.length} selected` : "no segment selected"}
        </div>
        <h3 style={{ margin: "4px 0 2px", fontSize: 16, fontWeight: 500 }}>
          {selected ? (selected.hint || "(unlabeled)") : "—"}
        </h3>
        {selected && (
          <div className="mono" style={{ fontSize: 11, color: "var(--text-2)" }}>
            {selected.id.slice(0, 8)}  ·  {fmtClockLocal(selected.start_sec)} → {selected.end_sec ? fmtClockLocal(selected.end_sec) : "(open)"}
          </div>
        )}
      </header>

      {selected && (
        <dl style={metaGrid}>
          <dt>origin</dt>
          <dd>
            <span className="mono" style={{
              padding: "1px 7px", fontSize: 10, border: `1px solid ${colorForSegment(selected)}`,
              color: colorForSegment(selected), borderRadius: 3, textTransform: "uppercase", letterSpacing: "0.08em",
            }}>
              {selected.origin}
            </span>
          </dd>
          <dt>status</dt>
          <dd className="mono" style={{ fontSize: 11 }}>{selected.status}</dd>
          <dt>duration</dt>
          <dd className="mono" style={{ fontSize: 11 }}>
            {selected.end_sec ? durFmt(selected.end_sec - selected.start_sec) : "(open)"}
          </dd>
          {selected.replaces.length > 0 && (
            <>
              <dt>replaces</dt>
              <dd className="mono" style={{ fontSize: 10, color: "var(--muted)", wordBreak: "break-all" }}>
                {selected.replaces.map((id) => id.slice(0, 8)).join(", ")}
              </dd>
            </>
          )}
        </dl>
      )}

      <div style={{ padding: "14px 16px", display: "grid", gridTemplateColumns: "1fr 1fr", gap: 6, borderBottom: "1px solid var(--line-soft)" }}>
        <button style={actBtn} onClick={onSplit} disabled={!selected}>
          ⌖ split @ playhead <span style={kbd}>S</span>
        </button>
        <button style={actBtn} onClick={onMerge} disabled={multiSelect.length < 2}>
          ⊞ merge selected <span style={kbd}>M</span>
        </button>
        <button style={actBtn} onClick={onRelabel} disabled={!selected}>
          ✎ relabel <span style={kbd}>R</span>
        </button>
        <button style={{ ...actBtn, color: "var(--danger)", borderColor: "color-mix(in oklch, var(--danger) 40%, var(--line))" }} onClick={onSuspend} disabled={!selected}>
          ⊘ suspend <span style={kbd}>⌫</span>
        </button>
      </div>

      <div style={{ padding: "12px 16px", color: "var(--muted)", fontSize: 11, lineHeight: 1.55 }}>
        <div className="mono" style={{ fontSize: 10, color: "var(--muted)", textTransform: "uppercase", letterSpacing: "0.12em", marginBottom: 8 }}>
          tips
        </div>
        <div>· drag a dashed boundary to move it (adjacent segments only)</div>
        <div>· shift-click segments to multi-select, then merge</div>
        <div>· click the ruler to set the playhead, then S to split</div>
        <div>· suspending propagates stale to any report using this segment</div>
      </div>

      <div style={{ flex: 1 }} />
      <div className="mono" style={{ padding: "10px 16px", borderTop: "1px solid var(--line-soft)", fontSize: 10, color: "var(--faint)" }}>
        playhead · {fmtClockLocal(playhead)}
      </div>
    </aside>
  );
};

// ── shared inline styles ─────────────────────────────────────────────────────
const stepBar = {
  display: "flex", alignItems: "center", gap: 12,
  padding: "12px 16px",
  borderBottom: "1px solid var(--line)",
  background: "var(--bg-2)",
};
const Step = ({ n, label, on, done }) => (
  <div style={{ display: "flex", alignItems: "center", gap: 8, color: on || done ? "var(--text)" : "var(--muted)", fontSize: 12 }}>
    <div style={{
      width: 18, height: 18, borderRadius: "50%",
      background: on ? "var(--accent)" : "transparent",
      border: `1px solid ${on || done ? "var(--accent)" : "var(--line)"}`,
      color: on ? "oklch(0.18 0.02 50)" : done ? "var(--accent)" : "var(--muted)",
      display: "grid", placeItems: "center",
      fontFamily: "var(--mono)", fontSize: 10,
    }}>
      {done ? "✓" : n}
    </div>
    {label}
  </div>
);
const Arrow = () => <span style={{ color: "var(--faint)" }}>›</span>;
const rangeReadout = {
  fontFamily: "var(--mono)", fontSize: 12, color: "var(--text-2)",
  padding: "5px 12px", border: "1px solid var(--line)", borderRadius: 6,
  background: "var(--bg)",
};
const subBar = {
  display: "flex", gap: 8, alignItems: "center",
  padding: "10px 16px",
  borderBottom: "1px solid var(--line-soft)",
  background: "var(--bg-2)",
};
const btn = {
  padding: "6px 10px",
  background: "var(--surface)",
  border: "1px solid var(--line)",
  borderRadius: 6,
  color: "var(--text-2)",
  fontSize: 12,
  cursor: "pointer",
  fontFamily: "var(--sans)",
};
const footerBar = {
  display: "flex", gap: 8, alignItems: "center",
  padding: "12px 16px",
  borderTop: "1px solid var(--line)",
  background: "var(--bg-2)",
};
const metaGrid = {
  margin: 0, padding: "14px 16px",
  display: "grid", gridTemplateColumns: "78px 1fr",
  gap: "8px 12px",
  borderBottom: "1px solid var(--line-soft)",
  fontSize: 12,
};
const actBtn = {
  padding: "8px 10px", textAlign: "left",
  background: "var(--surface)", border: "1px solid var(--line)",
  borderRadius: 6, color: "var(--text-2)", fontSize: 11,
  display: "flex", alignItems: "center", gap: 6,
  cursor: "pointer",
};
const kbd = {
  marginLeft: "auto",
  fontFamily: "var(--mono)", fontSize: 10, color: "var(--muted)",
  padding: "1px 5px", border: "1px solid var(--line)", borderRadius: 3,
};

// metaGrid dt/dd children need styling — apply via global selector workaround
// (we inject a tiny stylesheet once for the things that can't be done inline).
(function injectBuilderStyles() {
  if (document.getElementById("builder-styles")) return;
  const s = document.createElement("style");
  s.id = "builder-styles";
  s.textContent = `
    aside dl dt { font-family: var(--mono); font-size: 10px; color: var(--muted); text-transform: uppercase; letter-spacing: 0.1em; padding-top: 2px; }
    aside dl dd { margin: 0; color: var(--text); }
  `;
  document.head.appendChild(s);
})();

Object.assign(window, { BuilderView });
