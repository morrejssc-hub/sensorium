// Timeline core: ruler, tracks, clustering, fan-on-hover.

const { useState, useEffect, useRef, useMemo, useCallback, useLayoutEffect } = React;

const MIN_PPS = 0.35;
const MAX_PPS = 40;

const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));

const pad2 = (n) => String(n).padStart(2, "0");
const fmtClock = (ts) => {
  const d = new Date(ts * 1000);
  return `${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
};
const fmtClockShort = (ts) => {
  const d = new Date(ts * 1000);
  return `${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
};
const fmtDate = (ts) => {
  const d = new Date(ts * 1000);
  return `${d.getFullYear()}/${pad2(d.getMonth() + 1)}/${pad2(d.getDate())}`;
};

// Pick a major-tick interval (seconds) given pixels-per-second so labels don't crowd.
const pickInterval = (pps) => {
  // target: ~120px between major labels
  const target = 120 / pps;
  const steps = [1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 1800, 3600];
  for (const s of steps) if (s >= target) return s;
  return 3600;
};

// ── RULER ────────────────────────────────────────────────────────────────────
const Ruler = ({ viewStart, pps, width, playhead, onScrub, timeFormat }) => {
  const major = pickInterval(pps);
  const minor = major / 5;
  const firstMajor = Math.ceil(viewStart / major) * major;
  const firstMinor = Math.ceil(viewStart / minor) * minor;
  const viewEnd = viewStart + width / pps;

  const majorTicks = [];
  for (let t = firstMajor; t <= viewEnd; t += major) majorTicks.push(t);
  const minorTicks = [];
  for (let t = firstMinor; t <= viewEnd; t += minor) minorTicks.push(t);

  const xOf = (t) => (t - viewStart) * pps;

  const dragging = useRef(false);
  const onPointerDown = (e) => {
    dragging.current = true;
    e.currentTarget.setPointerCapture(e.pointerId);
    onScrub(viewStart + (e.nativeEvent.offsetX) / pps);
  };
  const onPointerMove = (e) => {
    if (!dragging.current) return;
    const rect = e.currentTarget.getBoundingClientRect();
    onScrub(viewStart + (e.clientX - rect.left) / pps);
  };
  const onPointerUp = (e) => {
    dragging.current = false;
    try { e.currentTarget.releasePointerCapture(e.pointerId); } catch {}
  };

  return (
    <div
      style={{
        position: "relative",
        height: 56,
        background: "linear-gradient(180deg, var(--bg-2), var(--bg))",
        borderBottom: "1px solid var(--line)",
        cursor: "ew-resize",
        userSelect: "none",
        overflow: "hidden",
      }}
      onPointerDown={onPointerDown}
      onPointerMove={onPointerMove}
      onPointerUp={onPointerUp}
      onPointerCancel={onPointerUp}
    >
      {/* minor ticks */}
      {minorTicks.map((t) => (
        <div key={`mn-${t}`} style={{
          position: "absolute", left: xOf(t), top: 40, width: 1, height: 8,
          background: "var(--line-soft)",
        }} />
      ))}
      {/* major ticks + labels */}
      {majorTicks.map((t) => (
        <React.Fragment key={`mj-${t}`}>
          <div style={{
            position: "absolute", left: xOf(t), top: 30, width: 1, height: 18,
            background: "var(--line)",
          }} />
          <div className="mono" style={{
            position: "absolute", left: xOf(t), top: 8, transform: "translateX(-50%)",
            fontSize: 11, color: "var(--text-2)", whiteSpace: "nowrap",
            letterSpacing: "0.02em",
          }}>
            {timeFormat === "clock-only" ? fmtClock(t) : `${fmtDate(t)}  ${fmtClock(t)}`}
          </div>
        </React.Fragment>
      ))}
      {/* playhead in ruler */}
      <div style={{
        position: "absolute", left: xOf(playhead), top: 0, bottom: 0, width: 0,
        borderLeft: "1.5px solid var(--accent)",
        pointerEvents: "none",
      }} />
      <div style={{
        position: "absolute", left: xOf(playhead), top: 0,
        transform: "translateX(-50%)",
        background: "var(--accent)", color: "oklch(0.18 0.02 50)",
        fontFamily: "var(--mono)", fontSize: 10, fontWeight: 600,
        padding: "2px 6px", borderRadius: 3, whiteSpace: "nowrap",
        pointerEvents: "none",
      }}>
        {fmtClock(playhead)}
      </div>
    </div>
  );
};

// ── CLUSTERING ───────────────────────────────────────────────────────────────
// Walk shots left-to-right; group any that overlap on screen given thumbWidth.
const cluster = (shots, viewStart, pps, thumbW, gap = 6) => {
  const out = [];
  for (const s of shots) {
    const x = (s.ts - viewStart) * pps;
    const last = out[out.length - 1];
    if (last && x < last.right + gap) {
      last.items.push(s);
      last.right = Math.max(last.right, x + thumbW);
    } else {
      out.push({ items: [s], left: x, right: x + thumbW });
    }
  }
  return out;
};

// ── TRACK ROW ────────────────────────────────────────────────────────────────
const TrackRow = ({ track, viewStart, pps, width, thumbW, thumbH, onPick, density, showLeaders }) => {
  const [hoverCluster, setHoverCluster] = useState(null);
  const rowRef = useRef(null);

  const clusters = useMemo(
    () => cluster(track.shots, viewStart, pps, thumbW, 6),
    [track.shots, viewStart, pps, thumbW]
  );

  const padY = density === "compact" ? 10 : 18;

  return (
    <div
      ref={rowRef}
      style={{
        position: "relative",
        height: thumbH + padY * 2,
        borderBottom: "1px solid var(--line-soft)",
        background: "var(--bg)",
      }}
      onPointerLeave={() => setHoverCluster(null)}
    >
      {/* horizontal track baseline */}
      <div style={{
        position: "absolute", left: 0, right: 0, top: padY + thumbH + 4,
        height: 1, background: "var(--line-soft)", opacity: 0.6,
      }} />

      {clusters.map((c, i) => {
        const first = c.items[0];
        const x = (first.ts - viewStart) * pps;
        if (x + thumbW < -40 || x > width + 40) return null; // cull offscreen
        const n = c.items.length;
        const isHover = hoverCluster === c;

        return (
          <div
            key={`c-${i}`}
            style={{
              position: "absolute",
              left: x,
              top: padY,
              width: thumbW,
              height: thumbH,
              zIndex: isHover ? 30 : 1,
            }}
            onPointerEnter={() => n > 1 && setHoverCluster(c)}
          >
            {/* stack offset shadows behind */}
            {n > 1 && [...Array(Math.min(n - 1, 3))].map((_, k) => (
              <div key={k} style={{
                position: "absolute",
                left: (k + 1) * 4,
                top:  (k + 1) * 4,
                width: thumbW, height: thumbH,
                borderRadius: 6,
                background: "var(--surface)",
                outline: "1px solid var(--line)",
                outlineOffset: -1,
                opacity: 0.55 - k * 0.12,
                zIndex: -1,
              }} />
            ))}

            <button
              onClick={() => onPick(first, c)}
              style={{
                display: "block",
                width: "100%", height: "100%",
                padding: 0, border: 0, background: "transparent",
                cursor: "pointer",
              }}
              title={first.title}
            >
              <Thumb shot={first} w={thumbW} h={thumbH} compact={density === "compact"} />
            </button>

            {n > 1 && (
              <div style={{
                position: "absolute",
                top: -6, right: -6,
                background: "var(--accent)",
                color: "oklch(0.18 0.02 50)",
                fontFamily: "var(--mono)",
                fontSize: 10,
                fontWeight: 700,
                padding: "2px 6px",
                borderRadius: 999,
                boxShadow: "0 2px 6px rgba(0,0,0,0.5)",
                pointerEvents: "none",
              }}>
                +{n - 1}
              </div>
            )}

            {/* tick mark down to baseline */}
            <div style={{
              position: "absolute",
              left: thumbW / 2,
              top: thumbH + 2,
              width: 1,
              height: 4,
              background: "var(--muted)",
              opacity: 0.7,
            }} />
          </div>
        );
      })}

      {/* Fan popover for hovered cluster */}
      {hoverCluster && hoverCluster.items.length > 1 && (
        <Fan
          cluster={hoverCluster}
          viewStart={viewStart}
          pps={pps}
          thumbW={thumbW}
          thumbH={thumbH}
          rowH={thumbH + padY * 2}
          padY={padY}
          showLeaders={showLeaders}
          onPick={onPick}
          density={density}
          parentWidth={width}
        />
      )}
    </div>
  );
};

// ── FAN POPOVER ──────────────────────────────────────────────────────────────
const Fan = ({ cluster, viewStart, pps, thumbW, thumbH, rowH, padY, showLeaders, onPick, density, parentWidth }) => {
  const n = cluster.items.length;
  const itemW = density === "compact" ? 110 : 134;
  const itemH = Math.round(itemW * (thumbH / thumbW));
  const gap = 6;
  const fanW = n * itemW + (n - 1) * gap;
  const center = (cluster.left + cluster.right) / 2;
  let fanLeft = clamp(center - fanW / 2, 8, parentWidth - fanW - 8);
  // Above the row, with some lift
  const lift = 12;
  const fanTop = -(itemH + 28 + lift);

  return (
    <div style={{
      position: "absolute",
      left: 0, top: 0, right: 0, bottom: 0,
      pointerEvents: "none",
      zIndex: 40,
    }}>
      {/* leader lines */}
      {showLeaders && cluster.items.map((s, i) => {
        const realX = (s.ts - viewStart) * pps;
        const fanX = fanLeft + i * (itemW + gap) + itemW / 2;
        const baseY = padY + thumbH + 4;
        return (
          <svg key={s.id} style={{
            position: "absolute",
            left: 0, top: fanTop + itemH + 18,
            width: parentWidth,
            height: baseY - (fanTop + itemH + 18) + 4,
            overflow: "visible",
            pointerEvents: "none",
          }}>
            <path
              d={`M ${fanX} 0 L ${fanX} 8 L ${realX + thumbW/2} ${baseY - (fanTop + itemH + 18) - 8} L ${realX + thumbW/2} ${baseY - (fanTop + itemH + 18)}`}
              fill="none"
              stroke="var(--accent)"
              strokeOpacity="0.55"
              strokeWidth="1"
              strokeDasharray="2 3"
            />
            <circle cx={realX + thumbW/2} cy={baseY - (fanTop + itemH + 18)} r="2.5" fill="var(--accent)" />
          </svg>
        );
      })}

      {/* the fan card */}
      <div style={{
        position: "absolute",
        left: fanLeft,
        top: fanTop,
        width: fanW,
        padding: 10,
        background: "var(--surface)",
        border: "1px solid var(--line)",
        borderRadius: 8,
        boxShadow: "0 16px 40px -8px rgba(0,0,0,0.6), 0 2px 0 oklch(1 0 0 / 0.04) inset",
        pointerEvents: "auto",
        display: "flex",
        gap,
      }}>
        {cluster.items.map((s) => (
          <button
            key={s.id}
            onClick={() => onPick(s, cluster)}
            style={{
              padding: 0, border: 0, background: "transparent",
              cursor: "pointer", display: "block",
              transition: "transform .12s ease",
            }}
            onMouseEnter={(e) => e.currentTarget.style.transform = "translateY(-2px)"}
            onMouseLeave={(e) => e.currentTarget.style.transform = "translateY(0)"}
          >
            <Thumb shot={s} w={itemW} h={itemH} compact />
            <div className="mono" style={{
              marginTop: 4, fontSize: 10, color: "var(--text-2)",
              whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis",
              width: itemW, textAlign: "left",
            }}>
              {fmtClock(s.ts)}
            </div>
          </button>
        ))}
      </div>
    </div>
  );
};

// ── TIMELINE (top-level pan/zoom container) ──────────────────────────────────
const Timeline = ({
  tracks, viewStart, setViewStart, pps, setPps, playhead, setPlayhead,
  onPick, density, showLeaders, timeFormat, leftColumnWidth,
}) => {
  const containerRef = useRef(null);
  const [width, setWidth] = useState(800);

  useLayoutEffect(() => {
    if (!containerRef.current) return;
    const ro = new ResizeObserver(([e]) => setWidth(e.contentRect.width));
    ro.observe(containerRef.current);
    return () => ro.disconnect();
  }, []);

  const thumbW = density === "compact" ? 120 : 168;
  const thumbH = density === "compact" ? 72  : 102;

  // ── wheel zoom (centered on cursor) ──
  const onWheel = useCallback((e) => {
    e.preventDefault();
    const rect = containerRef.current.getBoundingClientRect();
    const cursorX = e.clientX - rect.left;
    const tAtCursor = viewStart + cursorX / pps;
    // pinch-zoom on trackpad sends ctrlKey; we treat horizontal scroll as pan
    if (Math.abs(e.deltaX) > Math.abs(e.deltaY) && !e.ctrlKey) {
      setViewStart((v) => clamp(v + e.deltaX / pps, RANGE.start - 60, RANGE.end - width / pps + 60));
      return;
    }
    const factor = Math.exp(-e.deltaY * 0.0025);
    const next = clamp(pps * factor, MIN_PPS, MAX_PPS);
    const nextStart = tAtCursor - cursorX / next;
    setPps(next);
    setViewStart(clamp(nextStart, RANGE.start - 60, RANGE.end - width / next + 60));
  }, [viewStart, pps, width, setPps, setViewStart]);

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => el.removeEventListener("wheel", onWheel);
  }, [onWheel]);

  // ── drag-to-pan on the body (NOT the ruler — ruler scrubs) ──
  const pan = useRef(null);
  const onPanDown = (e) => {
    if (e.target.closest("button")) return; // let thumb clicks through
    pan.current = { x: e.clientX, start: viewStart };
    e.currentTarget.setPointerCapture(e.pointerId);
  };
  const onPanMove = (e) => {
    if (!pan.current) return;
    const dx = e.clientX - pan.current.x;
    setViewStart(clamp(pan.current.start - dx / pps, RANGE.start - 60, RANGE.end - width / pps + 60));
  };
  const onPanUp = (e) => {
    pan.current = null;
    try { e.currentTarget.releasePointerCapture(e.pointerId); } catch {}
  };

  // playhead vertical line across all rows
  const playX = (playhead - viewStart) * pps;

  return (
    <div style={{
      display: "flex", flex: 1, minHeight: 0, position: "relative",
      overflowY: "auto", overflowX: "hidden",
    }}>
      {/* Left labels column */}
      <div style={{
        width: leftColumnWidth,
        flexShrink: 0,
        borderRight: "1px solid var(--line)",
        background: "var(--bg-2)",
        display: "flex",
        flexDirection: "column",
      }}>
        <div style={{
          height: 56, borderBottom: "1px solid var(--line)",
          display: "flex", alignItems: "flex-end", padding: "0 14px 8px",
          color: "var(--muted)", fontSize: 11, letterSpacing: "0.08em", textTransform: "uppercase",
          position: "sticky", top: 0, background: "var(--bg-2)", zIndex: 26,
        }}>
          sources
        </div>
        {tracks.map((t) => (
          <div key={t.id} style={{
            padding: "14px 14px",
            height: thumbH + (density === "compact" ? 20 : 36),
            borderBottom: "1px solid var(--line-soft)",
            display: "flex", flexDirection: "column", justifyContent: "center",
          }}>
            <div style={{ fontWeight: 500, fontSize: 14, color: "var(--text)" }}>{t.label}</div>
            <div className="mono" style={{ marginTop: 4, fontSize: 10, color: "var(--muted)" }}>{t.sub}</div>
            <div className="mono" style={{ marginTop: 2, fontSize: 10, color: "var(--faint)" }}>
              {t.shots.length} captures
            </div>
          </div>
        ))}
      </div>

      {/* Right pannable area */}
      <div
        ref={containerRef}
        onPointerDown={onPanDown}
        onPointerMove={onPanMove}
        onPointerUp={onPanUp}
        onPointerCancel={onPanUp}
        style={{
          flex: 1,
          position: "relative",
          // Clip horizontal pan overflow without forcing a vertical scrollbar
          // here — outer container owns vertical scroll so labels stay aligned.
          overflowX: "clip",
          overflowY: "visible",
          cursor: pan.current ? "grabbing" : "grab",
          background:
            "repeating-linear-gradient(90deg, transparent 0 119px, oklch(1 0 0 / 0.012) 119px 120px), var(--bg)",
        }}
      >
        <div style={{ position: "sticky", top: 0, zIndex: 25 }}>
          <Ruler
            viewStart={viewStart}
            pps={pps}
            width={width}
            playhead={playhead}
            onScrub={setPlayhead}
            timeFormat={timeFormat}
          />
        </div>
        {tracks.map((t) => (
          <TrackRow
            key={t.id}
            track={t}
            viewStart={viewStart}
            pps={pps}
            width={width}
            thumbW={thumbW}
            thumbH={thumbH}
            onPick={onPick}
            density={density}
            showLeaders={showLeaders}
          />
        ))}

        {/* global playhead line through tracks */}
        {playX > -2 && playX < width + 2 && (
          <div style={{
            position: "absolute",
            left: playX,
            top: 56,
            bottom: 0,
            width: 0,
            borderLeft: "1.5px solid var(--accent)",
            opacity: 0.85,
            pointerEvents: "none",
            zIndex: 25,
          }} />
        )}
      </div>
    </div>
  );
};

Object.assign(window, { Timeline, fmtClock, fmtClockShort, fmtDate, clamp });
