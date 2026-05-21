// TimelineView — the SPA "main" surface (TODO.md §E).
//
// One zoomable horizontal time axis with several stacked lanes:
//
//   1. Segments lane (top): colored boxes per segment, draggable boundaries,
//      alt+click to split, shift+click to multi-select for merge.
//   2. Screenshot strip: a dense row of small thumbnails along the visible
//      range, pulled from `/api/envelopes` (screenshot source).
//   3. Active-window focus density: per-minute count of `active_window.changed`
//      events, rendered as a low-height area path (SVG).
//   4. Quickcapture markers: pin icons at every quickcapture envelope timestamp.
//   5. AFK band: gray strip wherever the spool says the user was afk.
//   6. VLM coverage band: tinted strip wherever a `vlm.window.described`
//      envelope covers the visible time.
//
// We deliberately do NOT pull in any new JS libs — everything is divs / SVG.
// Mouse-wheel = zoom, drag on the timeline body = pan (the segments lane
// captures pointer events itself for boundary drag / split / select).
//
// Side panel (right): slides in when a segment is selected. Header + hint
// input + user_description textarea + AI description (read-only) + envelopes
// list + suspend / re-describe buttons. PATCH/redescribe call helpers that
// will throw "not yet supported" until the backend chunk lands — the panel
// catches and displays the error.

const { useState: _tvUseState, useEffect: _tvUseEffect, useMemo: _tvUseMemo, useRef: _tvUseRef, useCallback: _tvUseCallback, useLayoutEffect: _tvUseLayoutEffect } = React;

// ── time helpers ─────────────────────────────────────────────────────────
function _fmtClockS(sec) {
  if (!Number.isFinite(sec)) return "—";
  const d = new Date(sec * 1000);
  const p = (n) => String(n).padStart(2, "0");
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}
function _fmtDateS(sec) {
  if (!Number.isFinite(sec)) return "—";
  const d = new Date(sec * 1000);
  const p = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}`;
}
function _durFmt(sec) {
  const s = Math.max(Math.round(sec), 0);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const r = s - h * 3600 - m * 60;
  if (h > 0) return `${h}h ${m}m`;
  if (m > 0) return `${m}m ${r}s`;
  return `${s}s`;
}

// ── range modes ──────────────────────────────────────────────────────────
const RANGE_MODES = [
  { id: "hour",  label: "hour",  spanSec: 3600 },
  { id: "day",   label: "day",   spanSec: 86400 },
  { id: "range", label: "range", spanSec: null },
];

// Pick a default range anchored at the most recent envelope (or "now"
// minus span if none). The SPA never assumes the user has data "today";
// the view re-centers around the freshest envelope so segments are visible.
function defaultRangeFor(mode, anchorSec) {
  const now = anchorSec != null ? anchorSec : Date.now() / 1000;
  const m = RANGE_MODES.find((x) => x.id === mode);
  if (!m || m.spanSec == null) {
    // range mode default: last hour. The picker overrides this.
    return { startSec: now - 3600, endSec: now };
  }
  return { startSec: now - m.spanSec, endSec: now };
}

// ── tick generation ──────────────────────────────────────────────────────
// Pick a "nice" tick interval based on visible span; matches what the
// existing capture timeline uses but lives inline here so this file is
// self-contained.
function pickTickInterval(spanSec) {
  // target ~8 major ticks; pick the closest "round" interval.
  const target = spanSec / 8;
  const CANDIDATES = [
    1, 5, 10, 30,
    60, 5 * 60, 10 * 60, 15 * 60, 30 * 60,
    3600, 2 * 3600, 3 * 3600, 6 * 3600, 12 * 3600,
    86400, 2 * 86400, 7 * 86400,
  ];
  let best = CANDIDATES[CANDIDATES.length - 1];
  for (const c of CANDIDATES) {
    if (c >= target) { best = c; break; }
  }
  return best;
}

// ── lane heights / layout ────────────────────────────────────────────────
const LANE = {
  segments:    96,
  vlmBand:     16,
  afkBand:     16,
  shots:       64,
  focus:       40,
  quickPins:   28,
};
const RULER_H = 36;
const SIDE_W  = 360;

// ── color helpers ────────────────────────────────────────────────────────
// SegmentOverlay (segments.jsx) already exports `colorForSegment`. Use it
// when present so the segments lane stays palette-consistent with the
// builder view.
function _segColor(seg) {
  if (typeof window.colorForSegment === "function") return window.colorForSegment(seg);
  // fallback palette mirror
  if (seg.status === "suspended") return "oklch(0.45 0.02 250)";
  const KEY = ["oklch(0.62 0.14 145)", "oklch(0.66 0.14 240)", "oklch(0.68 0.14 35)",
               "oklch(0.64 0.13 300)", "oklch(0.70 0.14 180)", "oklch(0.66 0.14 90)"];
  let h = 2166136261;
  for (let i = 0; i < (seg.id || "").length; i++) {
    h ^= (seg.id || "").charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return KEY[(h >>> 0) % KEY.length];
}

// ── TimelineView ─────────────────────────────────────────────────────────
const TimelineView = () => {
  // Range mode + concrete window.
  const [mode, setMode] = useState("hour");
  const [rangeStart, setRangeStart] = useState(() => defaultRangeFor("hour").startSec);
  const [rangeEnd, setRangeEnd] = useState(() => defaultRangeFor("hour").endSec);

  // Custom range inputs (only used in mode='range').
  const [customStart, setCustomStart] = useState("");
  const [customEnd, setCustomEnd] = useState("");

  // Data buckets.
  const [segments, setSegments] = useState([]);
  const [envelopes, setEnvelopes] = useState([]);
  const [afkRows, setAfkRows] = useState([]);
  const [includeSuspended, setIncludeSuspended] = useState(false);

  // Selection state.
  const [selectedId, setSelectedId] = useState(null);
  const [multiSelect, setMultiSelect] = useState([]);

  // Net status.
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState(null);
  const [toast, setToast] = useState(null);

  // Viewport state — viewStart in seconds, pps = pixels/second.
  // The visible time-window equals [viewStart, viewStart + viewWidthPx/pps].
  const wrapRef = useRef(null);
  const [viewWidth, setViewWidth] = useState(900);
  const [viewStart, setViewStart] = useState(rangeStart);
  const [pps, setPps] = useState(0.4);

  // Keep viewWidth in sync with the actual rendered timeline body.
  useLayoutEffect(() => {
    if (!wrapRef.current) return;
    const ro = new ResizeObserver(([e]) => {
      // body excludes the right side panel when a segment is selected
      const sidePad = selectedId ? SIDE_W : 0;
      setViewWidth(Math.max(e.contentRect.width - sidePad, 200));
    });
    ro.observe(wrapRef.current);
    return () => ro.disconnect();
  }, [selectedId]);

  // ── range fit ─────────────────────────────────────────────────────────
  // Whenever the range changes, fit pps so the whole range is visible at once.
  // The pan/zoom handlers let the user deviate from this baseline.
  const fitToRange = useCallback(() => {
    const span = Math.max(rangeEnd - rangeStart, 1);
    setPps(Math.max(viewWidth / span, 0.0001));
    setViewStart(rangeStart);
  }, [rangeStart, rangeEnd, viewWidth]);

  useEffect(() => { fitToRange(); }, [fitToRange]);

  // ── data load ─────────────────────────────────────────────────────────
  const reload = useCallback(async () => {
    setLoading(true); setError(null);
    try {
      // `loadEnvelopes` (in data.jsx) projects the envelope list into the
      // per-source tracks shape the capture view consumes. The timeline
      // view needs the raw envelope shape so it can route by `source` /
      // `kind` itself — `fetchEnvelopesFlat` hits the same backend route
      // without that projection.
      const [segs, envs, afk] = await Promise.all([
        loadSegments({ from: rangeStart, to: rangeEnd, includeSuspended }),
        fetchEnvelopesFlat(5000),
        fetchAfk(rangeStart, rangeEnd).catch(() => []),
      ]);
      setSegments(segs);
      setEnvelopes(envs);
      setAfkRows(afk);
    } catch (e) {
      setError(e.message || String(e));
    } finally {
      setLoading(false);
    }
  }, [rangeStart, rangeEnd, includeSuspended]);

  useEffect(() => { reload(); }, [reload]);

  // ── derived data filtered to visible range ────────────────────────────
  // We keep envelopes flat and partition them once per render — the visible
  // range is usually narrow enough that this is sub-millisecond.
  const visibleEnvs = useMemo(() => {
    return envelopes.filter((e) => e._ts >= rangeStart - 60 && e._ts <= rangeEnd + 60);
  }, [envelopes, rangeStart, rangeEnd]);

  const screenshotEnvs = useMemo(
    () => visibleEnvs.filter((e) => e.source === "screenshot" && e.blobs && e.blobs[0]),
    [visibleEnvs]
  );
  const activeWinEnvs = useMemo(
    () => visibleEnvs.filter((e) => e.kind === "active_window.changed"),
    [visibleEnvs]
  );
  const quickEnvs = useMemo(
    () => visibleEnvs.filter((e) => e.source === "quickcapture"),
    [visibleEnvs]
  );
  const vlmDescribedEnvs = useMemo(
    // The dispatcher emits these as source="vlm", kind="window.described"
    // (two separate fields, not one dotted string).
    () => visibleEnvs.filter((e) => e.source === "vlm" && e.kind === "window.described"),
    [visibleEnvs]
  );

  // Focus density: per-minute count of active_window.changed events. We
  // bucket into 60s windows aligned to the range start.
  const focusBuckets = useMemo(() => {
    const span = Math.max(rangeEnd - rangeStart, 1);
    // ~60 buckets default; widen for longer ranges so each is at least 60s.
    const bucketSec = Math.max(60, Math.ceil(span / 120));
    const n = Math.ceil(span / bucketSec);
    const arr = new Array(n).fill(0);
    for (const e of activeWinEnvs) {
      const off = e._ts - rangeStart;
      if (off < 0 || off >= span) continue;
      const i = Math.min(n - 1, Math.floor(off / bucketSec));
      arr[i]++;
    }
    return { bucketSec, buckets: arr };
  }, [activeWinEnvs, rangeStart, rangeEnd]);

  // ── viewport math ─────────────────────────────────────────────────────
  const xOf = (sec) => (sec - viewStart) * pps;
  const secOf = (x) => viewStart + x / pps;

  // wheel handler — zoom around cursor, shift+wheel pans.
  const onWheel = (e) => {
    e.preventDefault();
    const rect = wrapRef.current?.getBoundingClientRect();
    const x = rect ? e.clientX - rect.left - 0 : viewWidth / 2;
    if (e.shiftKey || e.metaKey) {
      // pan: 1 wheel notch ≈ 60px
      const delta = e.deltaY > 0 ? 60 : -60;
      setViewStart(viewStart + delta / pps);
    } else {
      const factor = e.deltaY > 0 ? 1 / 1.2 : 1.2;
      const newPps = Math.max(0.0001, pps * factor);
      // keep the point under the cursor at the same screen x.
      const anchorSec = secOf(x);
      setPps(newPps);
      setViewStart(anchorSec - x / newPps);
    }
  };

  // drag-to-pan on empty timeline body. The segments lane stops propagation
  // when the user is interacting with a boundary / fill so this doesn't fire
  // for those.
  const panRef = useRef(null);
  const onPanDown = (e) => {
    panRef.current = { startX: e.clientX, viewStartAtDown: viewStart };
    e.target.setPointerCapture?.(e.pointerId);
  };
  const onPanMove = (e) => {
    if (!panRef.current) return;
    const dx = e.clientX - panRef.current.startX;
    setViewStart(panRef.current.viewStartAtDown - dx / pps);
  };
  const onPanUp = (e) => {
    panRef.current = null;
    e.target.releasePointerCapture?.(e.pointerId);
  };

  // ── range mode change ─────────────────────────────────────────────────
  const applyMode = (next) => {
    setMode(next);
    if (next === "range") return; // custom inputs drive range
    // Anchor at the most recent envelope we have, or "now".
    const anchor = envelopes.length ? envelopes[envelopes.length - 1]._ts : Date.now() / 1000;
    const r = defaultRangeFor(next, anchor);
    setRangeStart(r.startSec);
    setRangeEnd(r.endSec);
  };

  const applyCustomRange = () => {
    const s = parseLocal(customStart);
    const e = parseLocal(customEnd);
    if (s == null || e == null || e <= s) {
      setError("invalid range — need end > start");
      return;
    }
    setError(null);
    setRangeStart(s);
    setRangeEnd(e);
  };

  // ── segment edit ops ──────────────────────────────────────────────────
  const refreshSegs = useCallback(async () => {
    try {
      const segs = await loadSegments({ from: rangeStart, to: rangeEnd, includeSuspended });
      setSegments(segs);
    } catch (e) { setError(e.message || String(e)); }
  }, [rangeStart, rangeEnd, includeSuspended]);

  const onSelectSegment = (seg, ev) => {
    if (ev && ev.shiftKey) {
      setMultiSelect((cur) => cur.includes(seg.id) ? cur.filter((x) => x !== seg.id) : [...cur, seg.id]);
      setSelectedId(seg.id);
    } else if (ev && ev.altKey && seg.status !== "suspended") {
      // alt-click anywhere on the segment splits at that exact point.
      const rect = wrapRef.current?.getBoundingClientRect();
      if (rect) {
        const atSec = Math.round(secOf(ev.clientX - rect.left));
        doSplit(seg.id, atSec);
      }
    } else {
      setMultiSelect([seg.id]);
      setSelectedId(seg.id);
    }
  };

  const doSplit = async (id, atSec) => {
    setError(null);
    try {
      await splitSegment(id, atSec);
      await refreshSegs();
    } catch (e) { setError(e.message || String(e)); }
  };

  const doMoveBoundary = async (leftId, rightId, atSec) => {
    setError(null);
    try {
      await moveSegmentBoundary(leftId, rightId, atSec);
      await refreshSegs();
    } catch (e) { setError(e.message || String(e)); }
  };

  const doMergeSelected = async () => {
    if (multiSelect.length < 2) return;
    setError(null);
    try {
      await mergeSegments(multiSelect);
      setMultiSelect([]); setSelectedId(null);
      await refreshSegs();
    } catch (e) { setError(e.message || String(e)); }
  };

  const doRunSegmenter = async () => {
    setError(null); setLoading(true);
    try {
      const r = await runSegmenter();
      setToast(`segmenter: read ${r.envelopes_read}, emitted ${r.segments_emitted}`);
      await reload();
    } catch (e) { setError(e.message || String(e)); }
    finally { setLoading(false); }
  };

  // Toast auto-dismiss.
  useEffect(() => {
    if (!toast) return;
    const t = setTimeout(() => setToast(null), 2400);
    return () => clearTimeout(t);
  }, [toast]);

  // ── side panel callbacks ──────────────────────────────────────────────
  const selected = useMemo(
    () => segments.find((s) => s.id === selectedId) || null,
    [segments, selectedId]
  );

  const onRelabel = async (hint) => {
    if (!selected) return;
    await relabelSegment(selected.id, hint || "");
    await refreshSegs();
  };

  const onPatchUserDesc = async (text) => {
    if (!selected) return;
    await patchUserDescription(selected.id, text);
    await refreshSegs();
  };

  const onRedescribe = async () => {
    if (!selected) return;
    return redescribeSegment(selected.id);
  };

  const onSuspend = async () => {
    if (!selected) return;
    await suspendSegment(selected.id);
    setSelectedId(null); setMultiSelect([]);
    await refreshSegs();
  };

  // ── render ────────────────────────────────────────────────────────────
  const visibleSegs = useMemo(
    () => (segments || []).filter((s) => includeSuspended || s.status === "active"),
    [segments, includeSuspended]
  );

  const totalHeight = LANE.segments + LANE.vlmBand + LANE.afkBand + LANE.shots + LANE.focus + LANE.quickPins;

  return (
    <div style={{ flex: 1, display: "flex", flexDirection: "column", minHeight: 0 }}>
      {/* toolbar */}
      <div style={tlToolbar}>
        <div style={{ display: "flex", gap: 4, padding: 3, background: "var(--surface)", border: "1px solid var(--line)", borderRadius: 6 }}>
          {RANGE_MODES.map((m) => (
            <button
              key={m.id}
              onClick={() => applyMode(m.id)}
              style={{
                padding: "4px 10px", fontSize: 11,
                background: mode === m.id ? "var(--surface-2)" : "transparent",
                color: mode === m.id ? "var(--text)" : "var(--muted)",
                border: 0, borderRadius: 4, cursor: "pointer",
              }}
            >{m.label}</button>
          ))}
        </div>
        {mode === "range" && (
          <>
            <input
              type="datetime-local"
              value={customStart}
              onChange={(e) => setCustomStart(e.target.value)}
              style={tlInput}
            />
            <span style={{ color: "var(--muted)", fontSize: 11 }}>→</span>
            <input
              type="datetime-local"
              value={customEnd}
              onChange={(e) => setCustomEnd(e.target.value)}
              style={tlInput}
            />
            <button style={tlBtn} onClick={applyCustomRange}>apply</button>
          </>
        )}
        <div style={{ width: 1, height: 22, background: "var(--line)" }} />
        <button style={tlBtn} onClick={doRunSegmenter} disabled={loading}>↻ rerun segmenter</button>
        <label style={tlChk}>
          <input
            type="checkbox"
            checked={includeSuspended}
            onChange={(e) => setIncludeSuspended(e.target.checked)}
          />
          show suspended
        </label>
        <button style={tlBtn} onClick={fitToRange}>fit range</button>
        {multiSelect.length >= 2 && (
          <button
            style={{ ...tlBtn, background: "var(--accent)", color: "oklch(0.18 0.02 50)", border: "1px solid var(--accent)" }}
            onClick={doMergeSelected}
          >
            ⊞ merge {multiSelect.length} selected
          </button>
        )}
        <div style={{ flex: 1 }} />
        <span className="mono" style={{ fontSize: 11, color: "var(--text-2)" }}>
          {_fmtDateS(rangeStart)} {_fmtClockS(rangeStart)} → {_fmtClockS(rangeEnd)} · {_durFmt(rangeEnd - rangeStart)} · {visibleSegs.filter((s) => s.status === "active").length} seg
        </span>
        {error && (
          <span className="mono" title={error} style={{ fontSize: 11, color: "var(--danger)", maxWidth: 300, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>{error}</span>
        )}
      </div>

      {/* body: timeline + side panel */}
      <div ref={wrapRef} style={{ flex: 1, display: "flex", position: "relative", minHeight: 0, overflow: "hidden" }}>
        <div
          style={{ flex: 1, position: "relative", overflow: "hidden", cursor: panRef.current ? "grabbing" : "default", background: "var(--bg)" }}
          onWheel={onWheel}
        >
          {/* ruler */}
          <Ruler
            viewStart={viewStart}
            pps={pps}
            width={viewWidth}
            rangeStart={rangeStart}
            rangeEnd={rangeEnd}
          />

          {/* timeline body — drag handler lives here so segment lane pointer-down stop bubbling */}
          <div
            onPointerDown={onPanDown}
            onPointerMove={onPanMove}
            onPointerUp={onPanUp}
            onPointerCancel={onPanUp}
            style={{
              position: "absolute",
              left: 0, right: 0,
              top: RULER_H, height: totalHeight,
              userSelect: "none",
            }}
          >
            {/* lane separators */}
            <LaneBg />

            {/* 1. segments lane */}
            <div style={{ position: "absolute", top: 0, left: 0, right: 0, height: LANE.segments }}>
              <SegmentsLane
                segments={visibleSegs}
                viewStart={viewStart}
                pps={pps}
                viewWidth={viewWidth}
                selectedId={selectedId}
                multiSelect={multiSelect}
                onSelectSegment={onSelectSegment}
                onMoveBoundary={doMoveBoundary}
              />
            </div>

            {/* 2. VLM coverage band */}
            <div style={{ position: "absolute", top: LANE.segments, left: 0, right: 0, height: LANE.vlmBand }}>
              <VlmBand envs={vlmDescribedEnvs} xOf={xOf} viewWidth={viewWidth} />
            </div>

            {/* 3. AFK band */}
            <div style={{ position: "absolute", top: LANE.segments + LANE.vlmBand, left: 0, right: 0, height: LANE.afkBand }}>
              <AfkBand rows={afkRows} xOf={xOf} viewWidth={viewWidth} />
            </div>

            {/* 4. screenshots strip */}
            <div style={{ position: "absolute", top: LANE.segments + LANE.vlmBand + LANE.afkBand, left: 0, right: 0, height: LANE.shots }}>
              <ScreenshotsLane envs={screenshotEnvs} xOf={xOf} viewWidth={viewWidth} pps={pps} />
            </div>

            {/* 5. focus density */}
            <div style={{ position: "absolute", top: LANE.segments + LANE.vlmBand + LANE.afkBand + LANE.shots, left: 0, right: 0, height: LANE.focus }}>
              <FocusDensityLane
                buckets={focusBuckets.buckets}
                bucketSec={focusBuckets.bucketSec}
                rangeStart={rangeStart}
                xOf={xOf}
                viewWidth={viewWidth}
                height={LANE.focus}
              />
            </div>

            {/* 6. quickcapture pins */}
            <div style={{ position: "absolute", top: LANE.segments + LANE.vlmBand + LANE.afkBand + LANE.shots + LANE.focus, left: 0, right: 0, height: LANE.quickPins }}>
              <QuickcaptureLane envs={quickEnvs} xOf={xOf} viewWidth={viewWidth} />
            </div>
          </div>

          {/* hint strip */}
          <div style={tlHints}>
            <Hint k="wheel" v="zoom" />
            <Hint k="⇧ wheel" v="pan" />
            <Hint k="drag" v="pan" />
            <Hint k="drag boundary" v="move-boundary" />
            <Hint k="alt-click" v="split @ point" />
            <Hint k="shift-click" v="multi-select" />
            <Hint k="right-click" v="open side panel" />
          </div>
        </div>

        {selected && (
          <SidePanel
            seg={selected}
            envelopes={envelopes}
            onRelabel={onRelabel}
            onPatchUserDesc={onPatchUserDesc}
            onRedescribe={onRedescribe}
            onSuspend={onSuspend}
            onClose={() => { setSelectedId(null); }}
          />
        )}
      </div>

      {toast && (
        <div style={tlToast}>{toast}</div>
      )}
    </div>
  );
};

// ── sub-components ───────────────────────────────────────────────────────

const Ruler = ({ viewStart, pps, width, rangeStart, rangeEnd }) => {
  const spanSec = width / pps;
  const interval = pickTickInterval(spanSec);
  const firstTick = Math.ceil(viewStart / interval) * interval;
  const ticks = [];
  for (let t = firstTick; t < viewStart + spanSec + interval; t += interval) {
    ticks.push(t);
  }
  return (
    <div style={{ position: "absolute", left: 0, right: 0, top: 0, height: RULER_H, background: "var(--bg-2)", borderBottom: "1px solid var(--line)" }}>
      {ticks.map((t) => {
        const x = (t - viewStart) * pps;
        if (x < -40 || x > width + 40) return null;
        const inRange = t >= rangeStart && t <= rangeEnd;
        return (
          <React.Fragment key={t}>
            <div style={{ position: "absolute", left: x, top: 0, bottom: 0, width: 1, background: inRange ? "var(--line)" : "var(--line-soft)" }} />
            <div className="mono" style={{ position: "absolute", left: x + 4, top: 6, fontSize: 10, color: inRange ? "var(--text-2)" : "var(--muted)" }}>
              {spanSec > 7200 ? `${_fmtDateS(t)} ${_fmtClockS(t)}` : _fmtClockS(t)}
            </div>
          </React.Fragment>
        );
      })}
      {/* range outline shading */}
      <div style={{
        position: "absolute",
        left: (rangeStart - viewStart) * pps,
        width: (rangeEnd - rangeStart) * pps,
        top: 0, bottom: 0,
        borderLeft: "1px solid var(--accent)",
        borderRight: "1px solid var(--accent)",
        pointerEvents: "none",
      }} />
    </div>
  );
};

const LaneBg = () => {
  let top = 0;
  const lanes = [
    { h: LANE.segments,  shade: "transparent" },
    { h: LANE.vlmBand,   shade: "color-mix(in oklch, var(--accent-2) 4%, transparent)" },
    { h: LANE.afkBand,   shade: "color-mix(in oklch, var(--muted) 4%, transparent)" },
    { h: LANE.shots,     shade: "transparent" },
    { h: LANE.focus,     shade: "color-mix(in oklch, var(--surface-2) 30%, transparent)" },
    { h: LANE.quickPins, shade: "transparent" },
  ];
  return (
    <>
      {lanes.map((l, i) => {
        const r = (
          <div
            key={i}
            style={{
              position: "absolute", left: 0, right: 0,
              top, height: l.h,
              background: l.shade,
              borderBottom: "1px solid var(--line-soft)",
              pointerEvents: "none",
            }}
          />
        );
        top += l.h;
        return r;
      })}
    </>
  );
};

const SegmentsLane = ({ segments, viewStart, pps, viewWidth, selectedId, multiSelect, onSelectSegment, onMoveBoundary }) => {
  const containerRef = useRef(null);
  const dragRef = useRef(null);
  const [dragX, setDragX] = useState(null);

  // shared global pointer listeners — see segments.jsx for the same idiom.
  useEffect(() => {
    const move = (e) => {
      const ctx = dragRef.current;
      if (!ctx) return;
      const rect = ctx.container.getBoundingClientRect();
      setDragX(e.clientX - rect.left);
    };
    const up = (e) => {
      const ctx = dragRef.current;
      if (!ctx) return;
      const rect = ctx.container.getBoundingClientRect();
      const x = e.clientX - rect.left;
      const sec = Math.round(viewStart + x / pps);
      dragRef.current = null;
      setDragX(null);
      onMoveBoundary && onMoveBoundary(ctx.left.id, ctx.right.id, sec);
    };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up);
    return () => {
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", up);
    };
  }, [viewStart, pps, onMoveBoundary]);

  const sorted = useMemo(
    () => [...(segments || [])].sort((a, b) => a.start_ts - b.start_ts),
    [segments]
  );

  return (
    <div
      ref={containerRef}
      onPointerDown={(e) => e.stopPropagation()}
      style={{ position: "absolute", inset: 0, pointerEvents: "auto" }}
    >
      {sorted.map((seg, i) => {
        const next = sorted[i + 1];
        const color = _segColor(seg);
        const xL = (seg.start_sec - viewStart) * pps;
        const xR = (((seg.end_sec ?? (viewStart + viewWidth / pps))) - viewStart) * pps;
        if (xR < -20 || xL > viewWidth + 20) return null;
        const width = Math.max(xR - xL, 0);
        const selected = selectedId === seg.id;
        const inMulti = multiSelect.includes(seg.id);
        const suspended = seg.status === "suspended";
        const fillBg = suspended
          ? `repeating-linear-gradient(45deg, transparent 0 4px, color-mix(in oklch, ${color} 50%, transparent) 4px 5px)`
          : `color-mix(in oklch, ${color} ${selected ? 28 : inMulti ? 22 : 14}%, transparent)`;
        const hint = seg.hint || "(unlabeled)";
        const sid = (seg.id || "").slice(0, 6);

        // Adjacent boundary draggable only between two active segments that share an edge.
        const prev = sorted[i - 1];
        const leftDraggable =
          prev && !suspended && prev.status === "active" && prev.end_ts === seg.start_ts;

        return (
          <React.Fragment key={seg.id}>
            {/* fill */}
            <div
              title={`#${sid} · ${hint} · ${seg.origin} · ${_durFmt((seg.end_sec ?? viewStart + viewWidth / pps) - seg.start_sec)}`}
              onClick={(e) => { e.stopPropagation(); onSelectSegment(seg, e); }}
              onDoubleClick={(e) => { e.stopPropagation(); onSelectSegment(seg, e); }}
              onContextMenu={(e) => { e.preventDefault(); e.stopPropagation(); onSelectSegment(seg, e); }}
              style={{
                position: "absolute",
                top: 12, bottom: 12,
                left: xL, width,
                background: fillBg,
                opacity: suspended ? 0.55 : 1,
                color,
                cursor: "pointer",
                boxShadow: selected
                  ? `inset 0  2px 0 ${color}, inset 0 -2px 0 ${color}`
                  : inMulti
                  ? `inset 0  1px 0 ${color}, inset 0 -1px 0 ${color}`
                  : "none",
                transition: "background 0.12s ease",
              }}
            />
            {/* left boundary */}
            <div
              style={{
                position: "absolute",
                top: 0, bottom: 0,
                left: xL,
                width: 0,
                borderLeft: i === 0 ? `2px solid ${color}` : `1.5px dashed ${color}`,
                cursor: leftDraggable ? "ew-resize" : "default",
              }}
              onPointerDown={(e) => {
                if (!leftDraggable) return;
                e.preventDefault();
                e.stopPropagation();
                dragRef.current = { left: prev, right: seg, container: containerRef.current };
                setDragX(xL);
              }}
            />
            {/* right-edge boundary on the very last segment (close it off) */}
            {!next && (
              <div
                style={{
                  position: "absolute",
                  top: 0, bottom: 0, left: xR, width: 0,
                  borderLeft: `2px solid ${color}`,
                }}
              />
            )}
            {/* label */}
            {width > 60 && (
              <div
                onClick={(e) => { e.stopPropagation(); onSelectSegment(seg, e); }}
                style={{
                  position: "absolute",
                  top: 16, left: xL + 8,
                  padding: "2px 7px",
                  fontFamily: "var(--mono)",
                  fontSize: 10,
                  color: selected ? "oklch(0.18 0.02 50)" : color,
                  background: selected ? color : `color-mix(in oklch, ${color} 18%, var(--bg-2))`,
                  border: selected ? "0" : `1px solid ${color}`,
                  borderRadius: 3,
                  letterSpacing: "0.02em",
                  whiteSpace: "nowrap",
                  cursor: "pointer",
                  userSelect: "none",
                  textDecoration: suspended ? "line-through" : "none",
                  opacity: suspended ? 0.7 : 1,
                }}
              >
                <span style={{
                  display: "inline-block",
                  width: 6, height: 6,
                  borderRadius: "50%",
                  background: seg.origin === "user" ? "transparent" : "currentColor",
                  boxShadow: seg.origin === "user" ? "inset 0 0 0 1.5px currentColor" : "none",
                  marginRight: 6,
                  verticalAlign: 1,
                }} />
                <span style={{ opacity: 0.65, marginRight: 6 }}>#{sid}</span>
                <span>{hint}</span>
              </div>
            )}
          </React.Fragment>
        );
      })}

      {dragX != null && (
        <div style={{
          position: "absolute",
          top: 0, bottom: 0, left: dragX, width: 0,
          borderLeft: "1.5px solid var(--accent)",
          pointerEvents: "none",
          zIndex: 5,
        }} />
      )}
    </div>
  );
};

const VlmBand = ({ envs, xOf, viewWidth }) => (
  <div style={{ position: "absolute", inset: 0, pointerEvents: "none" }}>
    {(envs || []).map((e, i) => {
      const ws = (e.payload && e.payload.window_start_ms) ? e.payload.window_start_ms / 1000 : null;
      const we = (e.payload && e.payload.window_end_ms) ? e.payload.window_end_ms / 1000 : null;
      if (ws == null || we == null) return null;
      const xL = xOf(ws);
      const xR = xOf(we);
      if (xR < 0 || xL > viewWidth) return null;
      return (
        <div
          key={e.event_id || i}
          title={`vlm coverage ${_fmtClockS(ws)} → ${_fmtClockS(we)}`}
          style={{
            position: "absolute",
            top: 3, bottom: 3,
            left: xL, width: Math.max(xR - xL, 1),
            background: "color-mix(in oklch, var(--accent-2) 28%, transparent)",
            border: "1px solid color-mix(in oklch, var(--accent-2) 60%, transparent)",
            borderRadius: 3,
          }}
        />
      );
    })}
    <div style={laneTag}>vlm</div>
  </div>
);

const AfkBand = ({ rows, xOf, viewWidth }) => (
  <div style={{ position: "absolute", inset: 0, pointerEvents: "none" }}>
    {(rows || []).filter((r) => r.state === "afk").map((r, i) => {
      const xL = xOf(r.start_ms / 1000);
      const xR = xOf(r.end_ms / 1000);
      if (xR < 0 || xL > viewWidth) return null;
      return (
        <div
          key={i}
          title={`afk ${_fmtClockS(r.start_ms / 1000)} → ${_fmtClockS(r.end_ms / 1000)}`}
          style={{
            position: "absolute",
            top: 3, bottom: 3,
            left: xL, width: Math.max(xR - xL, 1),
            background: "color-mix(in oklch, var(--muted) 32%, transparent)",
            border: "1px solid color-mix(in oklch, var(--muted) 50%, transparent)",
            borderRadius: 3,
          }}
        />
      );
    })}
    <div style={laneTag}>afk</div>
  </div>
);

const ScreenshotsLane = ({ envs, xOf, viewWidth, pps }) => {
  // Dense row of 16-24px-wide thumbnails. We pack them by ts and de-dup
  // adjacent envelopes whose center x lands within 18px of the previous one.
  const PACK_PX = 18;
  const out = [];
  let lastX = -1e9;
  for (const e of envs || []) {
    const x = xOf(e._ts);
    if (x < -PACK_PX || x > viewWidth + PACK_PX) continue;
    if (x - lastX < PACK_PX) continue;
    lastX = x;
    out.push({ x, env: e });
  }
  return (
    <div style={{ position: "absolute", inset: 0, pointerEvents: "none" }}>
      {out.map(({ x, env }) => {
        const path = env.blobs[0].path;
        return (
          <img
            key={env.event_id}
            src={`/blobs/${path}`}
            alt=""
            title={`${_fmtClockS(env._ts)} · ${env.source}`}
            style={{
              position: "absolute",
              left: x - PACK_PX / 2, top: 6,
              width: PACK_PX, height: LANE.shots - 12,
              objectFit: "cover",
              border: "1px solid var(--line)",
              borderRadius: 2,
              background: "var(--surface)",
              pointerEvents: "auto",
            }}
          />
        );
      })}
      <div style={laneTag}>shots</div>
    </div>
  );
};

const FocusDensityLane = ({ buckets, bucketSec, rangeStart, xOf, viewWidth, height }) => {
  if (!buckets || buckets.length === 0) {
    return <div style={{ position: "absolute", inset: 0, pointerEvents: "none" }}><div style={laneTag}>focus</div></div>;
  }
  const max = Math.max(1, ...buckets);
  // build a polygon path
  const pad = 4;
  const innerH = height - pad * 2;
  const points = [];
  for (let i = 0; i < buckets.length; i++) {
    const sec = rangeStart + i * bucketSec;
    const x = xOf(sec);
    const y = height - pad - (buckets[i] / max) * innerH;
    points.push([x, y]);
    // step shape — repeat at the next bucket boundary
    const x2 = xOf(sec + bucketSec);
    points.push([x2, y]);
  }
  // clamp
  const pts = points
    .filter(([x]) => x >= -10 && x <= viewWidth + 10)
    .map(([x, y]) => `${x.toFixed(1)},${y.toFixed(1)}`)
    .join(" ");
  return (
    <div style={{ position: "absolute", inset: 0, pointerEvents: "none" }}>
      <svg width="100%" height={height} style={{ display: "block" }}>
        <polyline
          points={pts}
          fill="none"
          stroke="var(--accent-2)"
          strokeWidth="1.4"
          strokeOpacity="0.7"
        />
        {/* base line */}
        <line x1="0" x2="100%" y1={height - pad} y2={height - pad} stroke="var(--line-soft)" strokeWidth="1" />
      </svg>
      <div style={laneTag}>focus</div>
    </div>
  );
};

const QuickcaptureLane = ({ envs, xOf, viewWidth }) => (
  <div style={{ position: "absolute", inset: 0, pointerEvents: "none" }}>
    {(envs || []).map((e) => {
      const x = xOf(e._ts);
      if (x < -10 || x > viewWidth + 10) return null;
      const note = (e.payload && (e.payload.note || e.payload.text)) || "";
      return (
        <div
          key={e.event_id}
          title={`${_fmtClockS(e._ts)} · ${e.kind}${note ? ` — ${note}` : ""}`}
          style={{
            position: "absolute",
            left: x - 5, top: 4,
            width: 10, height: 18,
            background: "var(--accent)",
            borderRadius: "2px 2px 5px 5px",
            boxShadow: "0 4px 8px -2px color-mix(in oklch, var(--accent) 60%, transparent)",
            pointerEvents: "auto",
            cursor: "default",
          }}
        />
      );
    })}
    <div style={laneTag}>quick</div>
  </div>
);

// ── side panel ───────────────────────────────────────────────────────────

const SidePanel = ({ seg, envelopes, onRelabel, onPatchUserDesc, onRedescribe, onSuspend, onClose }) => {
  const [hint, setHint] = useState(seg.hint || "");
  const [userDesc, setUserDesc] = useState("");
  const [aiDesc, setAiDesc] = useState(null);
  const [showEnvs, setShowEnvs] = useState(true);
  const [msg, setMsg] = useState(null);
  const [busy, setBusy] = useState(false);

  // Reset locals when the segment changes.
  useEffect(() => {
    setHint(seg.hint || "");
    setUserDesc(seg.user_description || "");
    setAiDesc(seg.ai_description || null);
    setMsg(null);
  }, [seg.id, seg.hint, seg.user_description, seg.ai_description]);

  // Try to pull richer detail (with envelopes + ai_description) — the
  // helper handles missing-backend gracefully.
  useEffect(() => {
    let alive = true;
    fetchSegmentDetail(seg.id).then((d) => {
      if (!alive) return;
      if (d && d.ai_description != null) setAiDesc(d.ai_description);
      if (d && d.user_description != null) setUserDesc(d.user_description);
    }).catch(() => { /* endpoint may be the basic one; ignore */ });
    return () => { alive = false; };
  }, [seg.id]);

  // Envelopes inside the segment window: we already have the full envelope
  // list in memory — filter locally to keep the panel snappy.
  const segEnvs = useMemo(() => {
    const start = seg.start_ts / 1000;
    const end = (seg.end_ts ?? Date.now()) / 1000;
    return (envelopes || []).filter((e) => e._ts >= start && e._ts <= end).slice(0, 200);
  }, [envelopes, seg.start_ts, seg.end_ts]);

  const wrap = async (fn, label) => {
    setBusy(true); setMsg(null);
    try {
      const r = await fn();
      if (r && r.status) setMsg(`${label}: ${r.status}`);
      else setMsg(`${label}: ok`);
    } catch (e) {
      setMsg(`${label} failed: ${e.message || e}`);
    } finally {
      setBusy(false);
    }
  };

  return (
    <aside style={{
      width: SIDE_W,
      borderLeft: "1px solid var(--line)",
      background: "var(--bg-2)",
      display: "flex", flexDirection: "column",
      minHeight: 0, overflow: "auto",
    }}>
      {/* header */}
      <header style={{ padding: "14px 16px", borderBottom: "1px solid var(--line)" }}>
        <div className="mono" style={{ fontSize: 10, color: "var(--muted)", textTransform: "uppercase", letterSpacing: "0.1em" }}>
          segment
        </div>
        <h3 style={{ margin: "4px 0 2px", fontSize: 15, fontWeight: 500 }}>
          {seg.hint || "(unlabeled)"}
        </h3>
        <div className="mono" style={{ fontSize: 11, color: "var(--text-2)" }}>
          #{seg.id.slice(0, 8)} · {_fmtClockS(seg.start_sec)} → {seg.end_sec ? _fmtClockS(seg.end_sec) : "open"} · {_durFmt((seg.end_sec ?? Date.now() / 1000) - seg.start_sec)}
        </div>
        <div style={{ marginTop: 8, display: "flex", gap: 6 }}>
          <span style={chipStyle(seg.origin === "user" ? "var(--accent-2)" : "var(--text-2)")}>{seg.origin}</span>
          <span style={chipStyle(seg.status === "suspended" ? "var(--danger)" : "var(--text-2)")}>{seg.status}</span>
          <div style={{ flex: 1 }} />
          <button onClick={onClose} style={tlBtn}>close</button>
        </div>
      </header>

      {/* hint */}
      <section style={panelSection}>
        <div style={panelLabel}>hint</div>
        <input
          value={hint}
          onChange={(e) => setHint(e.target.value)}
          placeholder="(unlabeled)"
          style={textInput}
        />
        <div style={{ display: "flex", gap: 6, marginTop: 6 }}>
          <button style={tlBtn} disabled={busy} onClick={() => wrap(() => onRelabel(hint), "relabel")}>save hint</button>
          <button style={tlBtn} disabled={busy} onClick={() => { setHint(""); wrap(() => onRelabel(""), "clear hint"); }}>clear</button>
        </div>
      </section>

      {/* user_description */}
      <section style={panelSection}>
        <div style={panelLabel}>user description</div>
        <textarea
          rows={4}
          value={userDesc}
          onChange={(e) => setUserDesc(e.target.value)}
          placeholder="what was this segment about?"
          style={{ ...textInput, resize: "vertical", minHeight: 72 }}
        />
        <div style={{ display: "flex", gap: 6, marginTop: 6, alignItems: "center" }}>
          <button style={tlBtn} disabled={busy} onClick={() => wrap(() => onPatchUserDesc(userDesc), "user description")}>save description</button>
          {seg.origin === "auto" && (
            <span className="mono" style={{ fontSize: 10, color: "var(--muted)" }}>
              (promoted to user-owned on save)
            </span>
          )}
        </div>
      </section>

      {/* ai_description */}
      {aiDesc != null && (
        <section style={panelSection}>
          <div style={panelLabel}>ai description</div>
          <div style={{
            background: "var(--surface)",
            border: "1px solid var(--line)",
            borderRadius: 5,
            padding: "8px 10px",
            fontSize: 12,
            color: "var(--text-2)",
            whiteSpace: "pre-wrap",
            lineHeight: 1.5,
          }}>{aiDesc}</div>
        </section>
      )}

      {/* actions */}
      <section style={panelSection}>
        <div style={panelLabel}>actions</div>
        <div style={{ display: "grid", gridTemplateColumns: "1fr 1fr", gap: 6 }}>
          <button style={tlBtn} disabled={busy} onClick={() => wrap(onRedescribe, "redescribe")}>↺ re-describe</button>
          {seg.status === "active" ? (
            <button style={{ ...tlBtn, color: "var(--danger)", borderColor: "color-mix(in oklch, var(--danger) 40%, var(--line))" }} disabled={busy} onClick={() => wrap(onSuspend, "suspend")}>⊘ suspend</button>
          ) : (
            <button style={tlBtn} disabled title="restore needs CLI for now">⤴ restore (cli)</button>
          )}
        </div>
        {msg && (
          <div className="mono" style={{ marginTop: 6, fontSize: 11, color: msg.includes("fail") ? "var(--danger)" : "var(--muted)" }}>
            {msg}
          </div>
        )}
      </section>

      {/* envelopes */}
      <section style={panelSection}>
        <button
          onClick={() => setShowEnvs((v) => !v)}
          style={{ ...panelLabel, display: "flex", alignItems: "center", gap: 6, cursor: "pointer", border: 0, background: "transparent", padding: 0 }}
        >
          <span>{showEnvs ? "▾" : "▸"}</span>
          <span>envelopes ({segEnvs.length})</span>
        </button>
        {showEnvs && (
          <div style={{ marginTop: 8, display: "flex", flexDirection: "column", gap: 4 }}>
            {segEnvs.length === 0 && (
              <div className="mono" style={{ fontSize: 11, color: "var(--muted)" }}>(none in window)</div>
            )}
            {segEnvs.map((e) => (
              <div
                key={e.event_id}
                style={{
                  display: "flex", gap: 8, alignItems: "center",
                  padding: "4px 6px",
                  background: "var(--surface)",
                  border: "1px solid var(--line-soft)",
                  borderRadius: 4,
                  fontSize: 11,
                }}
              >
                <span className="mono" style={{ color: "var(--muted)", flexShrink: 0 }}>
                  {_fmtClockS(e._ts)}
                </span>
                <span className="mono" style={{ color: "var(--text-2)", flexShrink: 0 }}>
                  {e.source}·{e.kind.split(".").pop()}
                </span>
                <span className="mono" style={{
                  color: "var(--faint)", flex: 1, minWidth: 0,
                  whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis",
                }}>
                  {_envPreview(e)}
                </span>
                {e.blobs && e.blobs[0] && /^image\//.test(e.blobs[0].mime) && (
                  <img
                    src={`/blobs/${e.blobs[0].path}`}
                    alt=""
                    style={{ width: 36, height: 24, objectFit: "cover", borderRadius: 2, border: "1px solid var(--line)" }}
                  />
                )}
              </div>
            ))}
          </div>
        )}
      </section>
    </aside>
  );
};

function _envPreview(e) {
  const p = e.payload || {};
  if (e.kind === "active_window.changed" && p.window) return p.window.title || p.window.app_name || "(focus)";
  if (e.kind === "quickcapture.note") return p.text || "";
  if (e.kind === "quickcapture.shot") return p.note || "(shot)";
  if (e.source === "screenshot" && p.monitor) return p.monitor.name || "monitor";
  if (e.kind === "vlm.window.described") return p.summary || p.text || "(vlm)";
  return "";
}

// ── small helpers ────────────────────────────────────────────────────────
function parseLocal(s) {
  if (!s) return null;
  // datetime-local emits "YYYY-MM-DDTHH:MM" (or with seconds). Treat as local
  // time and convert to unix seconds.
  const t = new Date(s);
  if (!Number.isFinite(t.getTime())) return null;
  return Math.floor(t.getTime() / 1000);
}

// Pull a flat envelope list for lane rendering. data.jsx's `loadEnvelopes`
// builds tracks (great for the capture view); the timeline view needs the
// raw shape so it can route by source/kind. We hit the same /api/envelopes
// endpoint with no transformation.
async function fetchEnvelopesFlat(limit = 5000) {
  const res = await fetch(`/api/envelopes?limit=${limit}`, { headers: { "accept": "application/json" } });
  if (!res.ok) throw new Error(`${res.status} ${res.statusText}`);
  const items = await res.json();
  for (const e of items) {
    e._ts = Date.parse(e.occurred_at) / 1000;
  }
  // The viewer's /api/envelopes returns newest-first (to match the legacy
  // capture view); the timeline assumes ascending order for thumbnail
  // packing and lane rendering, so re-sort here.
  items.sort((a, b) => a._ts - b._ts);
  return items;
}

// ── styles ───────────────────────────────────────────────────────────────
const tlToolbar = {
  height: 44, padding: "0 16px", gap: 10,
  display: "flex", alignItems: "center",
  background: "var(--bg-2)", borderBottom: "1px solid var(--line)",
};
const tlBtn = {
  padding: "4px 10px",
  background: "var(--surface)",
  border: "1px solid var(--line)",
  borderRadius: 6,
  color: "var(--text-2)",
  fontSize: 11,
  cursor: "pointer",
  fontFamily: "var(--sans)",
  whiteSpace: "nowrap",
};
const tlInput = {
  padding: "3px 7px",
  background: "var(--bg)",
  border: "1px solid var(--line)",
  borderRadius: 5,
  color: "var(--text-2)",
  fontSize: 11,
  fontFamily: "var(--mono)",
};
const tlChk = {
  display: "flex", alignItems: "center", gap: 6,
  fontSize: 11, color: "var(--text-2)",
};
const tlHints = {
  position: "absolute", left: 0, right: 0, bottom: 0,
  height: 26, padding: "0 16px",
  display: "flex", alignItems: "center", gap: 14,
  background: "var(--bg-2)", borderTop: "1px solid var(--line-soft)",
  fontSize: 10, color: "var(--muted)",
};
const tlToast = {
  position: "fixed", bottom: 30, left: "50%", transform: "translateX(-50%)",
  background: "var(--surface)", border: "1px solid var(--accent)",
  borderRadius: 6, padding: "6px 14px",
  color: "var(--text)", fontSize: 12, fontFamily: "var(--mono)",
  boxShadow: "0 8px 20px -8px rgba(0,0,0,0.5)",
  zIndex: 200,
};
const laneTag = {
  position: "absolute", top: 2, left: 4,
  fontFamily: "var(--mono)",
  fontSize: 9,
  color: "var(--faint)",
  textTransform: "uppercase",
  letterSpacing: "0.1em",
  pointerEvents: "none",
};
const panelSection = {
  padding: "12px 16px",
  borderBottom: "1px solid var(--line-soft)",
  display: "flex", flexDirection: "column", gap: 2,
};
const panelLabel = {
  fontFamily: "var(--mono)",
  fontSize: 10,
  color: "var(--muted)",
  textTransform: "uppercase",
  letterSpacing: "0.08em",
  marginBottom: 4,
};
const textInput = {
  padding: "6px 8px",
  background: "var(--bg)",
  border: "1px solid var(--line)",
  borderRadius: 4,
  color: "var(--text)",
  fontSize: 12,
  fontFamily: "var(--mono)",
  width: "100%",
  outline: "none",
};
function chipStyle(color) {
  return {
    fontFamily: "var(--mono)",
    fontSize: 10,
    padding: "2px 7px",
    background: `color-mix(in oklch, ${color} 15%, var(--surface))`,
    color,
    border: `1px solid ${color}`,
    borderRadius: 3,
    textTransform: "uppercase",
    letterSpacing: "0.08em",
  };
}
const Hint = ({ k, v }) => (
  <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
    <span className="mono" style={{
      padding: "1px 5px", borderRadius: 3,
      background: "var(--surface)", border: "1px solid var(--line)",
      color: "var(--text-2)", fontSize: 9,
    }}>{k}</span>
    <span>{v}</span>
  </div>
);

Object.assign(window, { TimelineView });
