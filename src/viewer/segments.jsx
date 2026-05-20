// SegmentOverlay — dashed boundaries + tinted fills + labels rendered on top
// of an existing Timeline track area. The Timeline draws raw envelopes; this
// component projects segments (from /api/segments) into the same time coords
// and lets the user click / drag to edit.
//
// Visual rules come from docs/ui-sketch.html:
//   * 1.5px dashed vertical line spans the full track area = soft boundary
//   * 2px solid line = hard / session boundary (first segment's start)
//   * 14% currentColor fill across the segment, 26% when selected
//   * label chip top-left of the segment with id + hint + origin marker
//   * suspended segments shown only when toggled, hatched in grey
//
// Color assignment is stable per segment id (fnv-hash → palette index) so a
// rerun of the segmenter doesn't flip every segment's hue.

const { useMemo: _segUseMemo } = React;

// Six oklch hues — matches docs/ui-sketch.html `--seg-*` variables.
const SEGMENT_PALETTE = [
  "oklch(0.62 0.14 145)", // green
  "oklch(0.66 0.14 240)", // blue
  "oklch(0.68 0.14  35)", // orange
  "oklch(0.64 0.13 300)", // violet
  "oklch(0.70 0.14 180)", // teal
  "oklch(0.66 0.14  90)", // yellow
];

const SUSPENDED_COLOR = "oklch(0.45 0.02 250)";

function colorForSegment(seg) {
  if (seg.status === "suspended") return SUSPENDED_COLOR;
  let h = 2166136261;
  const key = seg.id || "";
  for (let i = 0; i < key.length; i++) {
    h ^= key.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  return SEGMENT_PALETTE[(h >>> 0) % SEGMENT_PALETTE.length];
}

// Build small CSS strings inline so the file stays drop-in (no extra style sheet).
function fillStyle(color, selected) {
  // currentColor lets the hatch & box-shadow inherit from `color`.
  return {
    position: "absolute",
    top: 0,
    bottom: 0,
    color,
    backgroundColor: `color-mix(in oklch, ${color} ${selected ? 26 : 14}%, transparent)`,
    pointerEvents: "auto",
    cursor: "pointer",
    boxShadow: selected
      ? `inset 0  2px 0 color-mix(in oklch, ${color} 80%, transparent), inset 0 -2px 0 color-mix(in oklch, ${color} 80%, transparent)`
      : "none",
    transition: "background-color 0.12s ease",
    zIndex: 1,
  };
}

function suspendedFillStyle(color) {
  return {
    position: "absolute",
    top: 0,
    bottom: 0,
    color,
    background: `repeating-linear-gradient(45deg, transparent 0 4px, color-mix(in oklch, ${color} 50%, transparent) 4px 5px)`,
    opacity: 0.55,
    pointerEvents: "auto",
    cursor: "pointer",
    zIndex: 1,
  };
}

function boundaryStyle(color, dashed) {
  return {
    position: "absolute",
    top: 0,
    bottom: 0,
    width: 0,
    borderLeft: dashed ? `1.5px dashed ${color}` : `2px solid ${color}`,
    pointerEvents: "auto",
    cursor: "ew-resize",
    zIndex: 2,
  };
}

function labelStyle(color, selected, suspended) {
  if (selected) {
    return {
      position: "absolute",
      top: 4,
      fontFamily: "var(--mono)",
      fontSize: 10,
      fontWeight: 600,
      padding: "2px 7px",
      borderRadius: 3,
      color: "oklch(0.18 0.02 50)",
      background: color,
      boxShadow: `0 4px 12px -2px color-mix(in oklch, ${color} 60%, transparent)`,
      letterSpacing: "0.02em",
      whiteSpace: "nowrap",
      pointerEvents: "auto",
      cursor: "pointer",
      zIndex: 3,
      userSelect: "none",
    };
  }
  return {
    position: "absolute",
    top: 4,
    fontFamily: "var(--mono)",
    fontSize: 10,
    fontWeight: 600,
    padding: "2px 7px",
    borderRadius: 3,
    color,
    background: `color-mix(in oklch, ${color} 18%, var(--bg-2))`,
    border: `1px solid ${color}`,
    letterSpacing: "0.02em",
    whiteSpace: "nowrap",
    pointerEvents: "auto",
    cursor: "pointer",
    zIndex: 3,
    userSelect: "none",
    textDecoration: suspended ? "line-through" : "none",
    opacity: suspended ? 0.7 : 1,
  };
}

// One segment, including its left boundary + fill + label. The right edge
// gets drawn by the next segment's left boundary; we draw a final closing
// boundary inside SegmentOverlay so the very last segment is also bracketed.
const SegmentBlock = ({
  seg,
  xLeft,
  xRight,
  selected,
  onSelectSegment,
  onSegmentDrag,
}) => {
  const color = colorForSegment(seg);
  const width = Math.max(xRight - xLeft, 0);
  const suspended = seg.status === "suspended";

  const fill = suspended ? suspendedFillStyle(color) : fillStyle(color, selected);
  fill.left = xLeft;
  fill.width = width;

  const labelOriginStyle = {
    display: "inline-block",
    width: 6,
    height: 6,
    borderRadius: "50%",
    background: seg.origin === "user" ? "transparent" : "currentColor",
    boxShadow: seg.origin === "user" ? "inset 0 0 0 1.5px currentColor" : "none",
    marginRight: 6,
    verticalAlign: 1,
  };

  const hint = seg.hint || "(unlabeled)";
  const shortId = (seg.id || "").slice(0, 4);

  return (
    <>
      <div
        style={fill}
        title={`${shortId} · ${hint} · ${seg.origin}`}
        onClick={(e) => {
          e.stopPropagation();
          onSelectSegment(seg, e);
        }}
      />
      {width > 80 && (
        <div
          style={{ ...labelStyle(color, selected, suspended), left: xLeft + 6 }}
          onClick={(e) => {
            e.stopPropagation();
            onSelectSegment(seg, e);
          }}
        >
          <span style={labelOriginStyle} />
          <span style={{ opacity: selected ? 1 : 0.65, marginRight: 6 }}>#{shortId}</span>
          <span>{hint}</span>
        </div>
      )}
    </>
  );
};

const SegmentOverlay = ({
  segments,
  viewStart,
  pps,
  width,
  selectedId,
  onSelectSegment,
  onMoveBoundary,
  rangeStart, // optional clamp so we don't draw outside the report range
  rangeEnd,
}) => {
  const visible = useMemo(() => {
    if (!segments || segments.length === 0) return [];
    return segments.slice().sort((a, b) => a.start_ts - b.start_ts);
  }, [segments]);

  const xOf = (sec) => (sec - viewStart) * pps;

  // Drag state for moving a boundary between two adjacent active segments.
  const dragRef = useRef(null);
  const [dragX, setDragX] = useState(null);

  useEffect(() => {
    // Listeners are mounted once and guard on `dragRef.current` because a
    // re-mount on every drag-start (keyed by viewStart/pps) would race with
    // the boundary's onPointerDown — the cleanup might run between the
    // pointer-down and the first pointer-move, swallowing the drag. Guarding
    // here also means any stray pointerup after the drag finishes is a no-op
    // instead of a null deref.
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
      const sec = viewStart + x / pps;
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

  const containerRef = useRef(null);

  return (
    <div
      ref={containerRef}
      style={{
        position: "absolute",
        left: 0, right: 0, top: 0, bottom: 0,
        pointerEvents: "none",
        zIndex: 1,
      }}
    >
      {visible.map((seg, i) => {
        const next = visible[i + 1];
        const segStart = seg.start_sec;
        const segEnd = seg.end_sec ?? (rangeEnd ?? (viewStart + width / pps));
        const xL = xOf(segStart);
        const xR = xOf(segEnd);
        if (xR < -20 || xL > width + 20) return null;

        const isFirst = i === 0;
        const sharesEndWithNext =
          next && seg.end_ts != null && next.start_ts === seg.end_ts;

        return (
          <React.Fragment key={seg.id}>
            <SegmentBlock
              seg={seg}
              xLeft={xL}
              xRight={xR}
              selected={selectedId === seg.id}
              onSelectSegment={onSelectSegment}
            />
            {/* left boundary — solid for very first segment (hard / session start) */}
            <div
              style={{
                ...boundaryStyle(colorForSegment(seg), !isFirst),
                left: xL,
                cursor: i === 0 || seg.status === "suspended" ? "default" : "ew-resize",
              }}
              onPointerDown={(e) => {
                if (i === 0 || seg.status === "suspended") return;
                e.preventDefault();
                e.stopPropagation();
                const prev = visible[i - 1];
                // Only adjacent active segments can have their shared boundary
                // moved; the API enforces this too.
                if (!prev || prev.status === "suspended") return;
                if (prev.end_ts !== seg.start_ts) return;
                dragRef.current = { left: prev, right: seg, container: containerRef.current };
                setDragX(xL);
              }}
            />
            {/* close the final segment's right side with a hard boundary */}
            {!next && (
              <div
                style={{
                  ...boundaryStyle(colorForSegment(seg), false),
                  left: xR,
                  cursor: "default",
                }}
              />
            )}
          </React.Fragment>
        );
      })}

      {/* drag preview line */}
      {dragX != null && (
        <div
          style={{
            position: "absolute",
            top: 0, bottom: 0,
            left: dragX,
            borderLeft: "1.5px solid var(--accent)",
            zIndex: 5,
          }}
        />
      )}
    </div>
  );
};

// A small horizontal strip used by the Reports page — just colored fills with
// dashed dividers, no labels, no edit affordances. Good for "scrub a range".
const SegmentStrip = ({ segments, rangeStartSec, rangeEndSec, height = 28, onPick }) => {
  const span = Math.max(rangeEndSec - rangeStartSec, 1);
  const pct = (sec) => ((sec - rangeStartSec) / span) * 100;
  return (
    <div
      style={{
        position: "relative",
        height,
        width: "100%",
        background:
          "repeating-linear-gradient(90deg, transparent 0 calc(100% / 24 - 1px), var(--line-soft) calc(100% / 24 - 1px), var(--line-soft) calc(100% / 24)), var(--bg)",
        border: "1px solid var(--line)",
        borderRadius: 4,
        overflow: "hidden",
      }}
    >
      {(segments || []).map((seg) => {
        const color = colorForSegment(seg);
        const left = pct(seg.start_sec);
        const right = pct(seg.end_sec ?? rangeEndSec);
        if (right <= 0 || left >= 100) return null;
        const w = Math.max(right - left, 0.3);
        return (
          <div
            key={seg.id}
            title={`${(seg.hint || "(unlabeled)")} · ${new Date(seg.start_ts).toLocaleTimeString()} → ${seg.end_ts ? new Date(seg.end_ts).toLocaleTimeString() : "open"}`}
            onClick={() => onPick && onPick(seg)}
            style={{
              position: "absolute",
              left: `${left}%`,
              width: `${w}%`,
              top: 0, bottom: 0,
              backgroundColor: `color-mix(in oklch, ${color} 30%, transparent)`,
              borderLeft: `1px dashed ${color}`,
              borderRight: `1px dashed ${color}`,
              cursor: onPick ? "pointer" : "default",
            }}
          />
        );
      })}
    </div>
  );
};

Object.assign(window, { SegmentOverlay, SegmentStrip, colorForSegment });
