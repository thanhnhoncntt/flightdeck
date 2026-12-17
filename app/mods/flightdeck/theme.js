import { div, svg } from "gpui-kit";
import { h_flex } from "gpui-base";
import { theme, settings } from "herdr";

export const TEXT = { xs: 11, sm: 12, base: 13, lg: 15, xl: 18 };
export const RADIUS = { sm: 4, md: 6, card: 8, lg: 10 };

const GRAPHITE = {
  canvas: "#101012",
  lane: "#151517",
  card: "#1a1a1d",
  cardHover: "#222226",
  raised: "#26262a",
  line: "#242428",
  lineStrong: "#3a3a42",
  fg: "#ededef",
  muted: "#9c9ca4",
  dim: "#6e6e76",
  green: "#3ecf8e",
  amber: "#e5a93c",
  red: "#e5534b",
  blue: "#5ea1f8",
  teal: "#4fb3a5",
  primary: "#ededef",
  primaryFg: "#111113",
};

function isDarkHex(hex) {
  if (typeof hex !== "string" || !/^#[0-9a-f]{6}/i.test(hex)) return true;
  const r = parseInt(hex.slice(1, 3), 16);
  const g = parseInt(hex.slice(3, 5), 16);
  const b = parseInt(hex.slice(5, 7), 16);
  return 0.2126 * r + 0.7152 * g + 0.0722 * b < 110;
}

let monoCache = { at: 0, font: "Menlo" };

export function monoFont() {
  const now = Date.now();
  if (now - monoCache.at < 5000) return monoCache.font;
  let font = "Menlo";
  try {
    const f = settings()?.font_family;
    if (typeof f === "string" && f.trim()) font = f.trim();
  } catch {}
  monoCache = { at: now, font };
  return font;
}

export function alpha(hex, ratio) {
  if (!hex || typeof hex !== "string" || !hex.startsWith("#")) return hex;
  const clean = hex.length === 9 ? hex.slice(0, 7) : hex;
  if (clean.length !== 7) return hex;
  const byte = Math.max(0, Math.min(255, Math.round(ratio * 255)))
    .toString(16)
    .padStart(2, "0");
  return `${clean}${byte}`;
}

let tokenCache = { at: 0, val: null };

export function tokens() {
  const now = Date.now();
  if (tokenCache.val && now - tokenCache.at < 500) return tokenCache.val;
  const val = computeTokens();
  tokenCache = { at: now, val };
  return val;
}

function computeTokens() {
  let t = {};
  try {
    t = theme() ?? {};
  } catch {}
  if (isDarkHex(t.background)) {
    const g = GRAPHITE;
    return {
      dark: true,
      bg: g.canvas,
      surface: g.card,
      chrome: g.canvas,
      popover: g.card,
      raised: g.raised,
      hover: g.cardHover,
      selected: g.raised,
      border: g.line,
      borderStrong: g.lineStrong,
      input: g.lineStrong,
      fg: g.fg,
      muted: g.muted,
      dim: g.dim,
      primary: g.primary,
      primaryFg: g.primaryFg,
      working: g.amber,
      blocked: g.red,
      done: g.blue,
      success: g.green,
      warning: g.amber,
      error: g.red,
      info: g.teal,
      idle: g.dim,
    };
  }
  return {
    dark: false,
    borderStrong: t.input ?? t.border ?? "#c8c8ce",
    bg: t.background ?? "#141518",
    surface: t.surface ?? t.raised ?? "#1b1c20",
    chrome: t.chrome ?? "#101114",
    popover: t.popover ?? t.surface ?? "#1d1e22",
    raised: t.raised ?? "#24262b",
    hover: t.hover ?? t.accent ?? "#27292e",
    selected: t.selected ?? "#2b2e35",
    border: t.border ?? "#2e3036",
    input: t.input ?? t.border ?? "#353840",
    fg: t.foreground ?? "#f0f1f4",
    muted: t.muted ?? "#a3a8b5",
    dim: t.dim ?? "#6e7380",
    primary: t.solid ?? t.accent ?? "#e8e9ed",
    primaryFg: t.solid_foreground ?? t.accent_foreground ?? "#141518",
    working: t.working ?? t.ansi3 ?? "#e5a94c",
    blocked: t.blocked ?? t.ansi1 ?? "#f0705f",
    done: t.done ?? t.ansi4 ?? "#6ca4ff",
    success: t.ansi2 ?? "#4bb774",
    warning: t.ansi3 ?? "#e5a94c",
    error: t.ansi1 ?? "#f0705f",
    info: t.ansi6 ?? "#39b5a6",
    idle: t.idle ?? t.dim ?? "#6e7380",
  };
}

const surfaceMemo = new WeakMap();

export function surfaces(k = tokens()) {
  const cached = surfaceMemo.get(k);
  if (cached) return cached;
  const fresh = computeSurfaces(k);
  surfaceMemo.set(k, fresh);
  return fresh;
}

function computeSurfaces(k) {
  if (k.dark) {
    return {
      canvas: GRAPHITE.canvas,
      lane: GRAPHITE.lane,
      card: GRAPHITE.card,
      cardHover: GRAPHITE.cardHover,
      cardSel: GRAPHITE.cardHover,
      field: alpha(GRAPHITE.fg, 0.05),
      line: alpha(GRAPHITE.fg, 0.08),
      lineSoft: alpha(GRAPHITE.fg, 0.06),
      cardLine: alpha(GRAPHITE.fg, 0.07),
      cardLineHover: GRAPHITE.lineStrong,
      focus: alpha(GRAPHITE.fg, 0.3),
      company: GRAPHITE.blue,
      personal: GRAPHITE.teal,
    };
  }
  return {
    canvas: k.bg,
    lane: alpha(k.fg, 0.025),
    card: k.surface,
    cardHover: alpha(k.fg, 0.04),
    cardSel: alpha(k.fg, 0.06),
    field: alpha(k.fg, 0.05),
    line: alpha(k.fg, 0.08),
    lineSoft: alpha(k.fg, 0.06),
    cardLine: alpha(k.fg, 0.08),
    cardLineHover: alpha(k.fg, 0.18),
    focus: alpha(k.fg, 0.35),
    company: "#3b82f6",
    personal: "#0f9d8a",
  };
}

export function Icon(name, { size = 14, color = null } = {}) {
  let el = svg(`mods/flightdeck/icons/${name}.svg`).size(size).flex_none();
  if (color) el = el.text_color(color);
  return el;
}

export function Dot(color, size = 6, outline = false) {
  if (outline) {
    return div().size(size).flex_none().rounded(size / 2).border_1().border_color(color);
  }
  return div().size(size).flex_none().rounded(size / 2).bg(color);
}

export function SquareMark(color, size = 8) {
  return div().size(size).flex_none().rounded(size <= 6 ? 2 : 2.5).bg(color);
}

export function StatusDot(status, k, size = 8) {
  const color =
    status === "blocked" || status === "waiting_approval" || status === "waiting" || status === "error" || status === "failed"
      ? k.error
      : status === "working" || status === "running"
        ? k.working
        : status === "ok" || status === "done"
          ? k.success
          : k.idle;
  if (status === "idle" || status === "pending" || status === "paused" || status === "skipped") {
    return div().size(size).flex_none().rounded(size / 2).border_1().border_color(color);
  }
  return div().size(size).flex_none().rounded(size / 2).bg(color);
}

export function Badge(n, { tone = null, soft = false } = {}, k = tokens()) {
  return h_flex()
    .flex_none()
    .min_w(16)
    .h(16)
    .px(5)
    .rounded(8)
    .items_center()
    .justify_center()
    .bg(soft ? k.raised : (tone ?? k.done))
    .text_size(10)
    .font_medium()
    .font_family(monoFont())
    .text_color(soft ? k.muted : k.primaryFg)
    .child(typeof n === "number" && n > 99 ? "99+" : String(n));
}

export function Tag(label, { tone = null, dot = null } = {}, k = tokens()) {
  const s = surfaces(k);
  let bg = s.field;
  let fg = k.muted;
  if (tone === "blue") {
    bg = alpha(k.done, 0.14);
    fg = k.done;
  } else if (tone === "teal") {
    bg = alpha(s.personal, 0.14);
    fg = s.personal;
  } else if (tone === "red") {
    bg = alpha(k.error, 0.14);
    fg = k.error;
  } else if (tone === "amber") {
    bg = alpha(k.working, 0.14);
    fg = k.working;
  } else if (tone === "green") {
    bg = alpha(k.success, 0.14);
    fg = k.success;
  } else if (tone && typeof tone === "string" && tone.startsWith("#")) {
    bg = alpha(tone, 0.14);
    fg = tone;
  }
  return h_flex()
    .flex_none()
    .h(18)
    .px(6)
    .gap(4)
    .items_center()
    .rounded(4)
    .bg(bg)
    .text_size(TEXT.xs)
    .text_color(fg)
    .when(Boolean(dot), (el) => el.child(Dot(dot, 6)))
    .child(div().child(String(label)));
}

export function Button(
  id,
  {
    label = null,
    icon = null,
    iconRight = null,
    variant = "secondary",
    size = "md",
    disabled = false,
    tooltip = null,
    onClick = null,
    badge = null,
  } = {},
  k = tokens(),
) {
  const s = surfaces(k);
  const isIcon = size === "icon" || size === "icon-sm";
  const h = size === "sm" || size === "icon-sm" ? 24 : 28;
  const px = isIcon ? 0 : size === "sm" ? 9 : 12;
  const iconSize = size === "sm" || size === "icon-sm" ? 12 : 13;

  let bg = s.field;
  let fg = k.fg;
  let hoverBg = alpha(k.fg, 0.09);
  let hoverFg = k.fg;

  if (variant === "primary") {
    bg = disabled ? k.raised : k.primary;
    fg = disabled ? k.dim : k.primaryFg;
    hoverBg = disabled ? k.raised : k.fg;
    hoverFg = disabled ? k.dim : k.primaryFg;
  } else if (variant === "ghost") {
    bg = null;
    fg = disabled ? k.dim : k.muted;
    hoverBg = disabled ? null : s.field;
    hoverFg = disabled ? k.dim : k.fg;
  } else if (variant === "danger") {
    bg = null;
    fg = disabled ? k.dim : k.error;
    hoverBg = disabled ? null : alpha(k.error, 0.12);
    hoverFg = disabled ? k.dim : k.error;
  } else if (disabled) {
    bg = k.raised;
    fg = k.dim;
    hoverBg = k.raised;
    hoverFg = k.dim;
  }

  let el = h_flex()
    .id(id)
    .flex_none()
    .h(h)
    .px(px)
    .when(isIcon, (e) => e.w(h).justify_center())
    .gap(6)
    .items_center()
    .rounded(size === "icon-sm" ? 5 : 6)
    .text_size(TEXT.sm)
    .font_medium()
    .text_color(fg);

  if (bg) el = el.bg(bg);
  if (!disabled) {
    el = el.cursor_pointer().hover((st) => {
      let next = st.text_color(hoverFg);
      if (hoverBg) next = next.bg(hoverBg);
      return next;
    });
  }
  if (tooltip) el = el.tooltip(tooltip);
  if (!disabled && onClick) el = el.on_click(onClick);
  if (icon) el = el.child(Icon(icon, { size: iconSize, color: fg }));
  if (label !== null && label !== undefined && label !== "") {
    el = el.child(div().child(String(label)));
  }
  if (badge !== null && badge !== undefined && badge > 0) {
    el = el.child(Badge(badge, {}, k));
  }
  if (iconRight) el = el.child(Icon(iconRight, { size: 11, color: fg }));
  return el;
}

export function Segmented(id, items, activeId, onChange, k = tokens(), { fullWidth = false } = {}) {
  const s = surfaces(k);
  let track = h_flex().id(id).flex_none().p(2).gap(2).rounded(8).bg(s.field).items_center();
  if (fullWidth) track = track.w_full();

  return track.children(
    (items ?? []).map((item) => {
      const active = item.id === activeId;
      let btn = h_flex()
        .id(`${id}-${item.id}`)
        .h(22)
        .px(8)
        .gap(4)
        .items_center()
        .justify_center()
        .rounded(4)
        .text_size(TEXT.sm)
        .cursor_pointer()
        .when(fullWidth || item.flex1, (e) => e.flex_1().min_w(0))
        .when(active, (e) => e.bg(k.raised).text_color(k.fg).font_medium())
        .when(!active, (e) => e.text_color(k.dim).hover((st) => st.text_color(k.muted)))
        .on_click((_e, cx) => onChange(item.id, cx));
      if (item.tooltip) btn = btn.tooltip(item.tooltip);
      if (item.dot) btn = btn.child(Dot(item.dot, 6));
      if (item.square) btn = btn.child(SquareMark(item.square, 7));
      btn = btn.child(div().truncate().child(String(item.label)));
      if (item.count !== null && item.count !== undefined) {
        btn = btn.child(div().text_size(TEXT.xs).text_color(k.dim).child(String(item.count)));
      }
      return btn;
    }),
  );
}

export function Pill(id, label, { active = false, color = null, icon = null, count = null, tooltip = null, onClick = null } = {}, k = tokens()) {
  let el = h_flex()
    .id(id)
    .h(26)
    .px(8)
    .gap(4)
    .items_center()
    .rounded(RADIUS.md)
    .cursor_pointer()
    .text_size(TEXT.sm)
    .font_medium()
    .border_1()
    .border_color(active ? (color ?? k.primary) : k.border)
    .bg(active ? (color ? alpha(color, 0.18) : k.selected) : k.surface)
    .text_color(active ? (color ?? k.fg) : k.muted)
    .hover((s) => s.bg(k.hover).text_color(k.fg));
  if (tooltip) el = el.tooltip(tooltip);
  if (onClick) el = el.on_click(onClick);
  if (icon) el = el.child(Icon(icon, { size: 12, color: active ? (color ?? k.fg) : k.muted }));
  el = el.child(div().child(label));
  if (count !== null && count !== undefined) {
    el = el.child(div().text_size(TEXT.xs).text_color(k.dim).child(String(count)));
  }
  return el;
}

export function ActionBtn(id, { label = null, icon = null, tone = null, primary = false, size = "sm", tooltip = null, onClick = null } = {}, k = tokens()) {
  const h = size === "xs" ? 22 : size === "icon" ? 28 : 26;
  const px = size === "icon" ? 0 : size === "xs" ? 7 : 10;
  let el = h_flex()
    .id(id)
    .h(h)
    .px(px)
    .when(size === "icon", (e) => e.w(28).justify_center())
    .gap(4)
    .items_center()
    .rounded(RADIUS.md)
    .cursor_pointer()
    .text_size(size === "xs" ? TEXT.xs : TEXT.sm)
    .font_medium()
    .border_1()
    .border_color(primary ? (tone ?? k.primary) : tone ? alpha(tone, 0.45) : k.border)
    .bg(primary ? (tone ?? k.primary) : tone ? alpha(tone, 0.14) : k.surface)
    .text_color(primary ? k.primaryFg : (tone ?? k.fg))
    .hover((s) => s.bg(primary ? (tone ?? k.primary) : tone ? alpha(tone, 0.24) : k.hover));
  if (tooltip) el = el.tooltip(tooltip);
  if (onClick) el = el.on_click(onClick);
  if (icon) el = el.child(Icon(icon, { size: size === "xs" ? 11 : 13, color: primary ? k.primaryFg : (tone ?? k.muted) }));
  if (label) el = el.child(div().child(label));
  return el;
}

export function Mono(text, { size = TEXT.xs, color = null } = {}, k = tokens()) {
  return div()
    .flex_none()
    .font_family(monoFont())
    .text_size(size)
    .text_color(color ?? k.dim)
    .child(String(text));
}

export function Chip(label, { mono = true, color = null } = {}, k = tokens()) {
  const s = surfaces(k);
  let el = h_flex()
    .flex_none()
    .h(16)
    .px(4)
    .items_center()
    .rounded(RADIUS.sm)
    .bg(s.field)
    .text_size(10)
    .text_color(color ?? k.muted);
  if (mono) el = el.font_family(monoFont());
  return el.child(String(label));
}

export function ageText(ts, now = Date.now()) {
  if (!ts) return "";
  const secs = Math.max(0, Math.floor((now - ts) / 1000));
  if (secs < 60) return "now";
  const mins = Math.floor(secs / 60);
  if (mins < 60) return `${mins}m`;
  const hrs = Math.floor(mins / 60);
  if (hrs < 24) return `${hrs}h`;
  return `${Math.floor(hrs / 24)}d`;
}

export function timeClock(ts) {
  if (!ts) return "";
  const d = new Date(ts);
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  return `${hh}:${mm}`;
}

export function durText(startMs, endMs) {
  if (!startMs) return "";
  const secs = Math.max(0, Math.round(((endMs ?? Date.now()) - startMs) / 1000));
  if (secs < 60) return `${secs}s`;
  const m = Math.floor(secs / 60);
  const s = secs % 60;
  return s ? `${m}m ${s}s` : `${m}m`;
}
