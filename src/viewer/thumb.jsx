// Thumbnail visuals — fake screenshots drawn as SVG so the prototype works without imagery.
// Each thumb is a tinted "window" with a chrome bar + abstract content stripes,
// so the user can tell apps apart at a glance.

const Thumb = ({ shot, w = 168, h = 102, dimmed = false, compact = false }) => {
  const app = APPS[shot.app] || { hue: 220, label: shot.app, glyph: "·" };
  const bg   = `oklch(0.32 0.04 ${app.hue})`;
  const top  = `oklch(0.40 0.06 ${app.hue})`;
  const fg   = `oklch(0.85 0.08 ${app.hue})`;
  const fg2  = `oklch(0.62 0.06 ${app.hue})`;
  const accent = `oklch(0.72 0.16 ${app.hue})`;

  // deterministic "content" stripes — varies a bit by id
  const seed = [...shot.id].reduce((a,c) => a + c.charCodeAt(0), 0);
  const stripes = Array.from({ length: 7 }, (_, i) => {
    const r = ((seed * (i + 3)) % 100) / 100;
    return 0.25 + r * 0.7;
  });

  const chromeH = 14;
  const innerY = chromeH + 4;

  return (
    <div
      style={{
        width: w,
        height: h,
        borderRadius: 6,
        background: bg,
        boxShadow: dimmed
          ? "0 1px 0 oklch(0.32 0.01 250 / 0.9), 0 2px 8px rgba(0,0,0,0.35)"
          : "0 1px 0 oklch(0.42 0.01 250 / 0.9), 0 8px 24px -8px rgba(0,0,0,0.6), 0 2px 0 oklch(1 0 0 / 0.04) inset",
        overflow: "hidden",
        position: "relative",
        opacity: dimmed ? 0.55 : 1,
        outline: "1px solid oklch(1 0 0 / 0.05)",
        outlineOffset: -1,
        transition: "transform .14s ease, opacity .14s ease, box-shadow .14s ease",
      }}
    >
      {shot.imgSrc ? (
        <img
          src={shot.imgSrc}
          alt={shot.title || ""}
          loading="lazy"
          style={{
            width: "100%",
            height: "100%",
            objectFit: "cover",
            objectPosition: "top left",
            display: "block",
            background: bg,
          }}
        />
      ) : shot.note ? (
        // Text-only tile (quickcapture.note, or shot envelope with note but
        // missing blob). Paper-ish card with the body text clipped to the tile.
        <div
          style={{
            width: "100%",
            height: "100%",
            padding: "10px 12px 22px",
            boxSizing: "border-box",
            background: `linear-gradient(180deg, oklch(0.96 0.02 ${app.hue}), oklch(0.90 0.03 ${app.hue}))`,
            color: `oklch(0.22 0.03 ${app.hue})`,
            fontFamily: "var(--mono)",
            fontSize: 11,
            lineHeight: 1.35,
            letterSpacing: "-0.01em",
            whiteSpace: "pre-wrap",
            wordBreak: "break-word",
            overflow: "hidden",
            // Fade the bottom so long notes look truncated rather than chopped.
            maskImage: "linear-gradient(180deg, #000 70%, transparent)",
            WebkitMaskImage: "linear-gradient(180deg, #000 70%, transparent)",
          }}
          title={shot.note}
        >
          {shot.note}
        </div>
      ) : (
      <svg viewBox={`0 0 ${w} ${h}`} width={w} height={h} style={{ display: "block" }}>
        {/* chrome bar */}
        <rect x="0" y="0" width={w} height={chromeH} fill={top} />
        <circle cx="7"  cy={chromeH/2} r="2.2" fill="oklch(0.72 0.15 25)" />
        <circle cx="14" cy={chromeH/2} r="2.2" fill="oklch(0.78 0.13 90)" />
        <circle cx="21" cy={chromeH/2} r="2.2" fill="oklch(0.74 0.14 145)" />
        {/* title pill */}
        <rect x={w/2 - 28} y={3} width="56" height={chromeH - 6} rx="3" fill="oklch(1 0 0 / 0.10)" />

        {/* app glyph mark */}
        <g transform={`translate(${w - 22}, ${innerY + 2})`}>
          <rect x="0" y="0" width="16" height="16" rx="3" fill={accent} opacity="0.18" />
          <text x="8" y="11.5" textAnchor="middle" fontFamily="JetBrains Mono, monospace"
                fontSize="8" fontWeight="600" fill={accent}>{app.glyph}</text>
        </g>

        {/* sidebar */}
        <rect x="6" y={innerY} width="22" height={h - innerY - 6} rx="2" fill="oklch(1 0 0 / 0.06)" />
        {[0,1,2,3].map(i => (
          <rect key={i} x="9" y={innerY + 4 + i * 8} width={14} height="2.5" rx="1" fill={fg2} opacity="0.6" />
        ))}

        {/* content stripes */}
        {stripes.map((sw, i) => (
          <rect
            key={i}
            x="34"
            y={innerY + 4 + i * 10}
            width={(w - 44) * sw}
            height="3"
            rx="1.5"
            fill={i === 0 ? fg : fg2}
            opacity={i === 0 ? 0.95 : 0.5}
          />
        ))}

        {/* faint scanline texture for screen feel */}
        <g opacity="0.06">
          {Array.from({ length: Math.floor(h / 3) }).map((_, i) => (
            <rect key={i} x="0" y={i * 3} width={w} height="1" fill="#fff" />
          ))}
        </g>
      </svg>
      )}

      {!compact && (
        <div
          style={{
            position: "absolute",
            left: 6, right: 6, bottom: 4,
            fontFamily: "var(--mono)",
            fontSize: 9,
            color: "oklch(0.95 0.01 250)",
            textShadow: "0 1px 2px rgba(0,0,0,0.6)",
            whiteSpace: "nowrap",
            overflow: "hidden",
            textOverflow: "ellipsis",
            letterSpacing: "-0.01em",
          }}
        >
          {app.label.toLowerCase()} · {shot.title}
        </div>
      )}
    </div>
  );
};

window.Thumb = Thumb;
