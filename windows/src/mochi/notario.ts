// Notario — independent purple SLATE assistant character for Coucou.
// Visually distinct from Mochi (archival purple silhouette, notary monocle,
// animated quill & seal badge) and completely decoupled from Mochi's state.

export type NotarioMood = "idle" | "thinking" | "question" | "happy" | "error";

export interface NotarioStatus {
  /** True while SLATE has pending clarifications or active refining/queued notes. */
  is_notario_active: boolean;
  mood: NotarioMood;
  pendingCount: number;
  refiningCount: number;
}

export const NOTARIO_ID = "notario_slate";
export const NOTARIO_COLOR = "#8B5CF6";

const SVG_NS = "http://www.w3.org/2000/svg";

function svgEl<K extends keyof SVGElementTagNameMap>(
  tag: K,
  attrs: Record<string, string | number>,
  ...children: SVGElement[]
): SVGElementTagNameMap[K] {
  const el = document.createElementNS(SVG_NS, tag);
  for (const [k, v] of Object.entries(attrs)) el.setAttribute(k, String(v));
  for (const c of children) el.append(c);
  return el;
}

let uidCounter = 0;

export interface NotarioVisual {
  el: HTMLElement;
  setMood(mood: NotarioMood, badgeCount?: number): void;
}

/**
 * Creates a reusable Notario character element.
 *   - `size` in CSS px (e.g. 16-20 for notch mini, 26 for pill, 58 for SLATE hero).
 *   - Pure SVG + CSS animations so it has zero coupling to Mochi's BotEngine canvas.
 */
export function createNotarioVisual(size: number, variant: "mini" | "pill" | "hero" = "pill"): NotarioVisual {
  const uid = `notario-${++uidCounter}`;
  const gradId = `${uid}-body`;
  const rimId = `${uid}-rim`;

  const root = document.createElement("span");
  root.className = `notario-char notario-${variant}`;
  root.dataset.mood = "idle";
  root.style.width = `${size}px`;
  root.style.height = `${size}px`;

  const svg = svgEl("svg", {
    viewBox: "0 0 64 64",
    width: size,
    height: size,
    class: "notario-svg",
    "aria-hidden": "true",
  });

  const defs = svgEl(
    "defs",
    {},
    svgEl(
      "linearGradient",
      { id: gradId, x1: "0%", y1: "0%", x2: "100%", y2: "100%" },
      svgEl("stop", { offset: "0%", "stop-color": "#A78BFA" }),
      svgEl("stop", { offset: "48%", "stop-color": "#7C3AED" }),
      svgEl("stop", { offset: "100%", "stop-color": "#4C1D95" }),
    ),
    svgEl(
      "linearGradient",
      { id: rimId, x1: "0%", y1: "0%", x2: "0%", y2: "100%" },
      svgEl("stop", { offset: "0%", "stop-color": "#EDE9FE", "stop-opacity": "0.8" }),
      svgEl("stop", { offset: "100%", "stop-color": "#7C3AED", "stop-opacity": "0.1" }),
    ),
  );

  // Purple aura glow behind Notario
  const aura = svgEl("circle", {
    cx: 32,
    cy: 34,
    r: 24,
    fill: "#8B5CF6",
    class: "notario-aura",
  });

  // Notary beret / archival crest cap (distinct silhouette from round Mochi)
  const cap = svgEl("path", {
    d: "M15 21 C18 11, 46 11, 49 21 L46 24 C38 21, 26 21, 18 24 Z",
    fill: "#5B21B6",
    stroke: "#C4B5FD",
    "stroke-width": 1.3,
    "stroke-linejoin": "round",
  });

  // Archival tall rounded-shield body (notary robe / crest)
  const body = svgEl("path", {
    d: "M16 23 C16 17, 48 17, 48 23 L50 45 C50 53, 42 57, 32 57 C22 57, 14 53, 14 45 Z",
    fill: `url(#${gradId})`,
    stroke: `url(#${rimId})`,
    "stroke-width": 1.5,
  });

  // Subtle white/lavender notary collar V-tabs at bottom
  const collar = svgEl("path", {
    d: "M24 52 L32 57 L40 52 L36 47 L32 51 L28 47 Z",
    fill: "#EDE9FE",
    opacity: "0.85",
  });

  // Expressive eyes group
  const leftEye = svgEl("circle", { cx: 25, cy: 35, r: 3.1, fill: "#1E1038", class: "notario-eye" });
  const leftGlint = svgEl("circle", { cx: 26, cy: 34, r: 1.0, fill: "#FFFFFF", class: "notario-eye" });
  const rightEye = svgEl("circle", { cx: 39, cy: 35, r: 3.1, fill: "#1E1038", class: "notario-eye" });
  const rightGlint = svgEl("circle", { cx: 40, cy: 34, r: 1.0, fill: "#FFFFFF", class: "notario-eye" });

  // Happy arc eyes (shown only in happy mood)
  const happyEyes = svgEl(
    "g",
    { class: "notario-happy-eyes" },
    svgEl("path", { d: "M21 36 Q25 31 29 36", fill: "none", stroke: "#FEF3C7", "stroke-width": 2.4, "stroke-linecap": "round" }),
    svgEl("path", { d: "M35 36 Q39 31 43 36", fill: "none", stroke: "#FEF3C7", "stroke-width": 2.4, "stroke-linecap": "round" }),
  );

  // Classic notary gold monocle on right eye + delicate chain
  const monocle = svgEl(
    "g",
    { class: "notario-monocle" },
    svgEl("circle", {
      cx: 39,
      cy: 35,
      r: 6.4,
      fill: "rgba(254, 243, 199, 0.14)",
      stroke: "#FBBF24",
      "stroke-width": 1.7,
    }),
    svgEl("path", {
      d: "M45.2 37.5 Q48.5 43 46.5 49",
      fill: "none",
      stroke: "#FBBF24",
      "stroke-width": 1.1,
      "stroke-linecap": "round",
      opacity: "0.85",
    }),
  );

  // Floating notary quill (animates when thinking/processing)
  const quill = svgEl(
    "g",
    { class: "notario-quill" },
    svgEl("path", {
      d: "M53 15 C59 13, 61 20, 56 27 L50 34 L48 32 L52 24 C50 20, 50 17, 53 15 Z",
      fill: "#FDE68A",
      stroke: "#D97706",
      "stroke-width": 1.1,
      "stroke-linejoin": "round",
    }),
    svgEl("path", {
      d: "M50 34 L47.5 36.5",
      stroke: "#EDE9FE",
      "stroke-width": 1.5,
      "stroke-linecap": "round",
    }),
  );

  // Orbiting thought dots (visible when thinking/processing)
  const dots = svgEl(
    "g",
    { class: "notario-dots" },
    svgEl("circle", { cx: 23, cy: 9, r: 2.3, fill: "#DDD6FE", class: "notario-dot d1" }),
    svgEl("circle", { cx: 32, cy: 7, r: 2.6, fill: "#C4B5FD", class: "notario-dot d2" }),
    svgEl("circle", { cx: 41, cy: 9, r: 2.3, fill: "#A78BFA", class: "notario-dot d3" }),
  );

  // Amber-gold "?" wax seal badge (visible when question / needs_clarification)
  const qBadge = svgEl(
    "g",
    { class: "notario-qbadge" },
    svgEl("circle", { cx: 13, cy: 14, r: 9, fill: "#F59E0B", stroke: "#FEF3C7", "stroke-width": 1.4 }),
    svgEl("path", {
      d: "M10.8 11.6 C10.8 9.9, 15.2 9.9, 15.2 11.8 C15.2 13.1, 13.2 13.4, 13.2 14.9",
      fill: "none",
      stroke: "#1E1038",
      "stroke-width": 2,
      "stroke-linecap": "round",
    }),
    svgEl("circle", { cx: 13.2, cy: 17.6, r: 1.15, fill: "#1E1038" }),
  );

  const bodyGroup = svgEl(
    "g",
    { class: "notario-figure" },
    body,
    cap,
    collar,
    leftEye,
    leftGlint,
    rightEye,
    rightGlint,
    happyEyes,
    monocle,
  );

  svg.append(defs, aura, bodyGroup, quill, dots, qBadge);
  root.append(svg);

  // Optional tiny count pill for mini/pill variants when >1 pending
  const countEl = document.createElement("span");
  countEl.className = "notario-count";
  root.append(countEl);

  return {
    el: root,
    setMood(mood: NotarioMood, badgeCount = 0) {
      if (root.dataset.mood !== mood) root.dataset.mood = mood;
      if (badgeCount > 0 && variant !== "hero") {
        countEl.textContent = String(badgeCount);
        countEl.classList.add("on");
      } else {
        countEl.textContent = "";
        countEl.classList.remove("on");
      }
    },
  };
}
