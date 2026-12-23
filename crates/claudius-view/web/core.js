// The arithmetic of the map: no page, no network, so it runs in the Node tests too.
//
// A view is { cx, cz, scale }: the block in the middle of the screen and CSS px per block.

export const TILE = 512;
export const MIN_SCALE = 1 / 128;
export const MAX_SCALE = 32;

export const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));

/** Zoom level to load for `scale` device px per block. Levels 2..4 are textured; 1 does not exist. */
export function levelFor(scale, max = 4) {
  const z = Math.log2(scale);
  if (z >= 1.5 && max >= 2) return Math.min(max, Math.round(z));
  return clamp(Math.ceil(z - 0.25), -7, 0) + 0; // + 0: never -0
}

/** Blocks along the edge of one tile. */
export const tileBlocks = level => TILE * 2 ** -level;

/** Tiles on a screen of `w` x `h` px, those nearest to the middle first: [x, y]. */
export function visibleTiles(view, w, h, level) {
  const blocks = tileBlocks(level);
  const left = view.cx - w / 2 / view.scale, top = view.cz - h / 2 / view.scale;
  const right = left + w / view.scale, bottom = top + h / view.scale;
  const list = [];
  for (let y = Math.floor(top / blocks); y * blocks < bottom; y++)
    for (let x = Math.floor(left / blocks); x * blocks < right; x++)
      list.push([x, y, Math.hypot((x + 0.5) * blocks - view.cx, (y + 0.5) * blocks - view.cz)]);
  return list.sort((a, b) => a[2] - b[2]).map(([x, y]) => [x, y]);
}

/** Position of a tile on the screen. Neighbours round their common edge alike, so no seam opens. */
export function tileRect(view, w, h, level, x, y) {
  const blocks = tileBlocks(level);
  const sx = v => Math.round((v - view.cx) * view.scale + w / 2);
  const sy = v => Math.round((v - view.cz) * view.scale + h / 2);
  const x0 = sx(x * blocks), y0 = sy(y * blocks);
  return [x0, y0, sx((x + 1) * blocks) - x0, sy((y + 1) * blocks) - y0];
}

/** Block under a point of the screen. */
export const blockAt = (view, w, h, px, py) => ({
  x: Math.floor(view.cx + (px - w / 2) / view.scale),
  z: Math.floor(view.cz + (py - h / 2) / view.scale),
});

/** Zoom by `factor` keeping the block under (px, py) in place. */
export function zoomAt(view, w, h, px, py, factor) {
  const scale = clamp(view.scale * factor, MIN_SCALE, MAX_SCALE);
  const x = px - w / 2, y = py - h / 2;
  return {
    cx: view.cx + x / view.scale - x / scale,
    cz: view.cz + y / view.scale - y / scale,
    scale,
  };
}

/** The view that shows a rectangle of regions [x0, z0, x1, z1] in the part of the screen that is
 *  not covered: `pad` = px covered on the left, top, right and bottom. */
export function fitRegions([x0, z0, x1, z1], w, h, pad = [0, 0, 0, 0], max = 16) {
  const [l, t, r, b] = pad;
  const freeW = Math.max(64, w - l - r), freeH = Math.max(64, h - t - b);
  const scale = clamp(
    Math.min(freeW / ((x1 - x0 + 1) * TILE), freeH / ((z1 - z0 + 1) * TILE)), MIN_SCALE, max);
  return {
    cx: (x0 + x1 + 1) * TILE / 2 - (l - r) / 2 / scale,
    cz: (z0 + z1 + 1) * TILE / 2 - (t - b) / 2 / scale,
    scale,
  };
}

/** `x z`, `x, y, z` or a pasted `/tp @s x y z`: { x, z } or null. */
export function parsePlace(text) {
  const rest = text.trim().replace(/^\/?(tp|teleport)\s+/i, "").replace(/^@\w+(\[[^\]]*\])?\s+/, "");
  const parts = rest.split(/[\s,;]+/).filter(Boolean);
  if (parts.length !== 2 && parts.length !== 3) return null;
  if (!parts.every(p => /^[+-]?\d+(\.\d+)?$/.test(p))) return null;
  const n = parts.map(Number);
  const [x, z] = n.length === 2 ? n : [n[0], n[2]];
  return Math.abs(x) <= 3e7 && Math.abs(z) <= 3e7 ? { x, z } : null;
}

/** Where a portal leads: { dim, x, z }, or null for other dimensions. */
export function portal(dim, x, z) {
  if (dim === "minecraft:overworld")
    return { dim: "minecraft:the_nether", x: Math.floor(x / 8), z: Math.floor(z / 8) };
  if (dim === "minecraft:the_nether") return { dim: "minecraft:overworld", x: x * 8, z: z * 8 };
  return null;
}

/** Distance of grid lines: chunks, else regions, else nothing. */
export function gridStep(scale) {
  if (16 * scale >= 12) return 16;
  return TILE * scale >= 12 ? TILE : 0;
}

/** A round length of at most `room` px: { blocks, px }. */
export function scaleBar(scale, room = 120) {
  const most = room / scale;
  const ten = 10 ** Math.floor(Math.log10(most));
  const blocks = Math.max(1, [5, 2, 1].map(n => n * ten).find(n => n <= most));
  return { blocks, px: blocks * scale };
}

/** The query of `/tile`, `/probe`, ... for one picture. */
export const query = p => Object.entries(p).map(([k, v]) => `${k}=${encodeURIComponent(v)}`).join("&");

/** The picture settings a state asks the server for. */
export function pictureOf(s, day) {
  const layer = s.mode === "layer";
  return {
    d: day,
    dim: s.dim,
    lo: layer ? s.y : Math.min(s.lo, s.hi),
    hi: layer ? s.y : Math.max(s.lo, s.hi),
    g: layer && s.ghost ? 1 : 0,
  };
}

/** Settings found in a link. Anything missing or senseless is left out. */
export function readLink(search) {
  const q = new URLSearchParams(search), out = {};
  const num = (key, name = key) => {
    const text = q.get(key);
    if (text !== null && text.trim() !== "" && Number.isFinite(+text)) out[name] = +text;
  };
  num("d", "day");
  num("base");
  num("cx");
  num("cz");
  num("scale");
  if (out.scale !== undefined) out.scale = clamp(out.scale, MIN_SCALE, MAX_SCALE);
  if (q.get("dim")) out.dim = q.get("dim");
  if (["layer", "range"].includes(q.get("mode"))) out.mode = q.get("mode");
  if (["overlay", "split"].includes(q.get("cmp"))) out.cmp = q.get("cmp");
  num("hi", out.mode === "layer" ? "y" : "hi");
  if (out.mode !== "layer") num("lo");
  if (q.has("g")) out.ghost = q.get("g") !== "0";
  if (q.has("grid")) out.grid = q.get("grid") !== "0";
  return out;
}

/** The link that `readLink` turns back into this state. */
export function writeLink(s, day) {
  const q = { d: day, dim: s.dim, mode: s.mode };
  if (s.mode === "layer") Object.assign(q, { hi: s.y, g: s.ghost ? 1 : 0 });
  else Object.assign(q, { lo: s.lo, hi: s.hi });
  if (s.base !== null) Object.assign(q, { base: s.base, cmp: s.cmp });
  if (s.grid) q.grid = 1;
  Object.assign(q, { cx: Math.round(s.cx), cz: Math.round(s.cz), scale: +s.scale.toPrecision(4) });
  return "?" + query(q).replaceAll("%3A", ":");
}
