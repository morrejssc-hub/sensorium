// ReportsView — list of generated reports + "scrub a range to start a new
// report" strip. The mini timeline at the top shows today's active segments
// as colored fills; dragging across it picks a range that drops into the
// side panel; pressing "edit segments →" hands off to the builder view via
// the hash router.

const { useState: _repUseState, useEffect: _repUseEffect, useMemo: _repUseMemo, useRef: _repUseRef } = React;

function dayBoundsSec(epochSec) {
  const d = new Date(epochSec * 1000);
  const start = new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime() / 1000;
  return { start, end: start + 24 * 3600 };
}

function fmtRange(startSec, endSec) {
  const a = new Date(startSec * 1000);
  const b = new Date(endSec * 1000);
  const dur = Math.max(endSec - startSec, 0);
  const h = Math.floor(dur / 3600);
  const m = Math.floor((dur % 3600) / 60);
  const pad = (n) => String(n).padStart(2, "0");
  return {
    date: `${a.getFullYear()}/${pad(a.getMonth() + 1)}/${pad(a.getDate())}`,
    range: `${pad(a.getHours())}:${pad(a.getMinutes())} → ${pad(b.getHours())}:${pad(b.getMinutes())}`,
    dur: h > 0 ? `${h}h ${m}m` : `${m}m`,
  };
}

const ReportsView = ({ onOpenBuilder }) => {
  const [reports, setReports] = useState([]);
  const [segments, setSegments] = useState([]);
  const [day, setDay] = useState(() => Math.floor(Date.now() / 1000));
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState(null);
  const [includeStale, setIncludeStale] = useState(true);

  const [brush, setBrush] = useState(null); // {startSec, endSec}
  const [note, setNote] = useState("");

  const bounds = useMemo(() => dayBoundsSec(day), [day]);

  const refresh = async () => {
    setLoading(true);
    setError(null);
    try {
      const [rs, segs] = await Promise.all([
        loadReports({ includeStale }),
        loadSegments({ from: bounds.start, to: bounds.end, includeSuspended: false }),
      ]);
      setReports(rs);
      setSegments(segs);
    } catch (e) {
      setError(e.message || String(e));
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => { refresh(); /* eslint-disable-line */ }, [bounds.start, includeStale]);

  // Brush drag on the mini strip.
  const stripRef = useRef(null);
  const dragRef = useRef(null);
  useEffect(() => {
    const move = (e) => {
      if (!dragRef.current) return;
      const rect = stripRef.current.getBoundingClientRect();
      const x = Math.max(0, Math.min(rect.width, e.clientX - rect.left));
      const sec = bounds.start + (x / rect.width) * (bounds.end - bounds.start);
      const start = Math.min(dragRef.current.anchor, sec);
      const end = Math.max(dragRef.current.anchor, sec);
      setBrush({ startSec: start, endSec: end });
    };
    const up = () => { dragRef.current = null; };
    window.addEventListener("pointermove", move);
    window.addEventListener("pointerup", up);
    return () => {
      window.removeEventListener("pointermove", move);
      window.removeEventListener("pointerup", up);
    };
  }, [bounds.start, bounds.end]);

  const onStripDown = (e) => {
    const rect = stripRef.current.getBoundingClientRect();
    const x = Math.max(0, Math.min(rect.width, e.clientX - rect.left));
    const sec = bounds.start + (x / rect.width) * (bounds.end - bounds.start);
    dragRef.current = { anchor: sec };
    setBrush({ startSec: sec, endSec: sec });
  };

  const brushIds = useMemo(() => {
    if (!brush) return [];
    return segments
      .filter((s) => s.end_sec == null || s.end_sec > brush.startSec)
      .filter((s) => s.start_sec < brush.endSec)
      .map((s) => s.id);
  }, [brush, segments]);

  const goBuilder = () => {
    if (!brush || brush.endSec <= brush.startSec) return;
    onOpenBuilder({
      rangeStartSec: brush.startSec,
      rangeEndSec: brush.endSec,
      seedNote: note,
    });
  };

  const bumpDay = (delta) => setDay((d) => d + delta * 86400);

  // mini-strip math (% over the 24h day)
  const span = bounds.end - bounds.start;
  const pct = (sec) => Math.max(0, Math.min(100, ((sec - bounds.start) / span) * 100));

  return (
    <div style={{ flex: 1, display: "flex", flexDirection: "column", minHeight: 0 }}>
      {/* day picker / mini strip header */}
      <div style={{
        padding: "16px 26px 8px",
        background: "var(--bg-2)",
        borderBottom: "1px solid var(--line)",
      }}>
        <div style={{ display: "flex", alignItems: "baseline", gap: 12, marginBottom: 8 }}>
          <h4 className="mono" style={{ margin: 0, fontSize: 11, color: "var(--muted)", textTransform: "uppercase", letterSpacing: "0.1em" }}>
            {new Date(bounds.start * 1000).toDateString()} · scrub a range to start a new report
          </h4>
          <div style={{ flex: 1 }} />
          <button className="mono" onClick={() => bumpDay(-1)} style={btnSmall}>◀ prev</button>
          <button className="mono" onClick={() => setDay(Math.floor(Date.now() / 1000))} style={btnSmall}>today</button>
          <button className="mono" onClick={() => bumpDay(1)} style={btnSmall}>next ▶</button>
        </div>

        <div
          ref={stripRef}
          onPointerDown={onStripDown}
          style={{
            position: "relative",
            height: 36,
            cursor: "crosshair",
            userSelect: "none",
          }}
        >
          <SegmentStrip segments={segments} rangeStartSec={bounds.start} rangeEndSec={bounds.end} height={36} />
          {brush && (
            <div
              style={{
                position: "absolute",
                top: 0, bottom: 0,
                left: `${pct(brush.startSec)}%`,
                width: `${pct(brush.endSec) - pct(brush.startSec)}%`,
                background: "color-mix(in oklch, var(--accent) 14%, transparent)",
                borderLeft: "1.5px solid var(--accent)",
                borderRight: "1.5px solid var(--accent)",
                pointerEvents: "none",
              }}
            >
              <div style={{
                position: "absolute", top: -22, left: "50%", transform: "translateX(-50%)",
                background: "var(--accent)", color: "oklch(0.18 0.02 50)",
                fontFamily: "var(--mono)", fontSize: 10, fontWeight: 600,
                padding: "2px 8px", borderRadius: 3, whiteSpace: "nowrap",
              }}>
                {new Date(brush.startSec * 1000).toLocaleTimeString()} → {new Date(brush.endSec * 1000).toLocaleTimeString()}
                {" · "}{brushIds.length} seg
              </div>
            </div>
          )}
        </div>
      </div>

      {/* main: list + side panel */}
      <div style={{ flex: 1, display: "grid", gridTemplateColumns: "1fr 360px", minHeight: 0 }}>
        <div style={{ overflowY: "auto" }}>
          {loading && (
            <div className="mono" style={{ padding: 20, color: "var(--muted)" }}>loading…</div>
          )}
          {error && (
            <div className="mono" style={{ padding: 20, color: "var(--danger)" }}>error: {error}</div>
          )}
          {!loading && !error && reports.length === 0 && (
            <div className="mono" style={{ padding: 20, color: "var(--muted)" }}>
              no reports yet — scrub a range above and click "edit segments →"
            </div>
          )}
          {reports.map((r) => {
            const f = fmtRange(r.range_start / 1000, r.range_end / 1000);
            const title = (r.body_md || "").split("\n")[0].replace(/^#+\s*/, "").slice(0, 120) || "(no body yet)";
            const blurb = (r.body_md || "").split("\n").slice(1).join(" ").slice(0, 200);
            return (
              <div key={r.id} style={repRow} onClick={() => onOpenBuilder({
                rangeStartSec: r.range_start / 1000,
                rangeEndSec: r.range_end / 1000,
                reportId: r.id,
              })}>
                <div className="mono" style={{ fontSize: 11, color: "var(--text-2)", lineHeight: 1.5 }}>
                  <div style={{ color: "var(--text)" }}>{f.date}</div>
                  <div style={{ color: "var(--muted)" }}>{f.range}</div>
                  <div style={{ color: "var(--faint)", marginTop: 6 }}>{f.dur} · {r.segment_ids.length} seg</div>
                </div>
                <div>
                  <div style={{ fontSize: 15, fontWeight: 500, color: "var(--text)", marginBottom: 4 }}>{title}</div>
                  {blurb && (
                    <div style={{ fontSize: 12, color: "var(--muted)", lineHeight: 1.55 }}>{blurb}…</div>
                  )}
                </div>
                <div style={{ display: "flex", flexDirection: "column", alignItems: "flex-end", gap: 8 }}>
                  {r.stale && <span className="mono" style={staleTag}>stale</span>}
                  <span className="mono" style={{ fontSize: 10, color: "var(--muted)" }}>{r.id.slice(0, 8)}</span>
                </div>
              </div>
            );
          })}
        </div>

        <aside style={{ borderLeft: "1px solid var(--line)", background: "var(--bg-2)", padding: 22, overflowY: "auto" }}>
          <h3 style={{ margin: "0 0 6px", fontSize: 14, fontWeight: 500 }}>New report</h3>
          <div style={{ color: "var(--muted)", fontSize: 12, marginBottom: 18, lineHeight: 1.5 }}>
            Drag across the strip above to pick a range, then go to the editor to confirm segments.
          </div>

          <label style={sideLabel}>range</label>
          <div className="mono" style={{
            padding: "8px 10px", background: "var(--bg)", border: "1px solid var(--line)",
            borderRadius: 6, fontSize: 12, color: brush ? "var(--text)" : "var(--muted)",
          }}>
            {brush
              ? `${new Date(brush.startSec * 1000).toLocaleString()} → ${new Date(brush.endSec * 1000).toLocaleTimeString()}`
              : "(nothing selected)"}
          </div>

          <label style={sideLabel}>seed note (optional)</label>
          <textarea
            value={note}
            onChange={(e) => setNote(e.target.value)}
            placeholder='e.g. "afternoon push on viewer UI"'
            rows={3}
            style={{
              width: "100%", padding: "8px 10px",
              background: "var(--bg)", border: "1px solid var(--line)", borderRadius: 6,
              color: "var(--text)", fontFamily: "var(--mono)", fontSize: 12,
              outline: "none", resize: "vertical",
            }}
          />

          <div style={{ marginTop: 22, display: "flex", gap: 8 }}>
            <button
              style={{ ...btnSmall, flex: 1 }}
              onClick={() => { setBrush(null); setNote(""); }}
            >
              clear
            </button>
            <button
              disabled={!brush || brush.endSec <= brush.startSec}
              onClick={goBuilder}
              style={{
                ...btnSmall, flex: 2,
                background: brush ? "var(--accent)" : "var(--surface)",
                color: brush ? "oklch(0.18 0.02 50)" : "var(--muted)",
                border: `1px solid ${brush ? "var(--accent)" : "var(--line)"}`,
                fontWeight: 500,
              }}
            >
              edit segments →
            </button>
          </div>

          <div style={{
            marginTop: 22, paddingTop: 16, borderTop: "1px solid var(--line-soft)",
            color: "var(--muted)", fontSize: 11, lineHeight: 1.6,
          }}>
            <label style={{ display: "flex", alignItems: "center", gap: 6, cursor: "pointer" }}>
              <input
                type="checkbox"
                checked={includeStale}
                onChange={(e) => setIncludeStale(e.target.checked)}
              />
              show stale reports
            </label>
          </div>
        </aside>
      </div>
    </div>
  );
};

const btnSmall = {
  padding: "6px 10px",
  background: "var(--surface)",
  border: "1px solid var(--line)",
  borderRadius: 6,
  color: "var(--text-2)",
  fontSize: 12,
  cursor: "pointer",
  fontFamily: "var(--mono)",
};

const sideLabel = {
  display: "block",
  fontFamily: "var(--mono)",
  fontSize: 10,
  textTransform: "uppercase",
  letterSpacing: "0.1em",
  color: "var(--muted)",
  marginBottom: 6,
  marginTop: 14,
};

const repRow = {
  padding: "18px 26px",
  borderBottom: "1px solid var(--line-soft)",
  display: "grid",
  gridTemplateColumns: "110px 1fr auto",
  gap: 22,
  alignItems: "center",
  cursor: "pointer",
};

const staleTag = {
  fontSize: 9,
  padding: "2px 7px",
  border: "1px solid var(--danger)",
  borderRadius: 3,
  color: "var(--danger)",
  textTransform: "uppercase",
  letterSpacing: "0.08em",
};

Object.assign(window, { ReportsView });
