// The page of `claudius view`. core.js holds the arithmetic, this file the state, the network
// and the controls.
import * as core from "./core.js";

const $ = id => document.getElementById(id);
const canvas = $("map"), ctx = canvas.getContext("2d");
const MAX_IMAGES = 600;      // about 1 MB each
const MAX_REQUESTS = 6;
const POLL_MS = 4000;

const link = core.readLink(location.search);
const s = {
  dim: "minecraft:overworld", mode: "range", lo: -64, hi: 319, y: 63, ghost: true, grid: false,
  base: null, cmp: "overlay", split: 0.5, cx: 0, cz: 0, scale: 0.5, ...link,
};
let snapshots = [];          // {day, snapshot, errors}, oldest first
let at = 0;                  // index of the shown day
let dims = {};               // dimension -> [x0, z0, x1, z1, lowest y, highest y]
let pin = null;              // the selected block column {x, z}
let changes = { key: "", list: [], at: -1 };
let ready = false;

const today = () => snapshots[at]?.day;
const nameOf = day => snapshots.find(d => d.day === day)?.snapshot ?? `day ${day}`;
const short = id => id.replace(/^minecraft:/, "");
const comparing = () => s.base !== null && s.base !== today();
const rect = () => canvas.getBoundingClientRect();

// ---------------------------------------------------------------- tiles

const clientId = crypto.getRandomValues(new Uint32Array(2)).join("-");
const images = new Map();    // url -> {img, state: loading | done | failed}, least recent first
const requests = new Set();  // AbortControllers of tiles under way
let generation = 0, wanted = "";

/** A new picture is wanted: drop what is under way for the old one, here and on the server. */
function newGeneration() {
  generation++;
  for (const r of requests) r.abort();
  requests.clear();
  for (const [url, e] of images) if (e.state === "loading") images.delete(url);
  fetch(`/cancel?cid=${clientId}&gen=${generation}`).catch(() => {});
}

function load(url) {
  const known = images.get(url);
  if (known) {
    images.delete(url);
    images.set(url, known);
    return known;
  }
  if (requests.size >= MAX_REQUESTS) return null;
  const entry = { img: null, state: "loading" };
  const mine = generation, control = new AbortController();
  const drop = () => { if (images.get(url) === entry) images.delete(url); };
  images.set(url, entry);
  requests.add(control);
  (async () => {
    try {
      const r = await fetch(`${url}&cid=${clientId}&gen=${mine}`, { signal: control.signal });
      if (r.status === 409) return drop();
      const img = r.status === 200 ? await createImageBitmap(await r.blob()) : null;
      if (mine !== generation) {
        img?.close();
        return drop();
      }
      entry.img = img;       // 204: nothing there, which is an answer too
      entry.state = r.ok ? "done" : "failed";
    } catch {
      if (control.signal.aborted) drop();
      else entry.state = "failed";
    } finally {
      requests.delete(control);
      draw();
    }
  })();
  for (const [old, e] of images) {
    if (images.size <= MAX_IMAGES) break;
    if (e.state === "loading") continue;
    images.delete(old);
    e.img?.close();
  }
  return entry;
}

const dpr = () => Math.max(1, devicePixelRatio || 1);
/** The view in device px: tiles are placed on whole px of the screen. */
const device = () => ({ cx: s.cx, cz: s.cz, scale: s.scale * dpr() });

/** The pictures a day needs, in drawing order. `side`: part of the screen for the wipe. */
function layersOf(day) {
  const p = core.pictureOf(s, day), scale = s.scale * dpr();
  const normal = { p, level: core.levelFor(scale) };
  if (s.base === null || s.base === day) return [normal];
  if (s.cmp === "split")
    return [{ ...normal, p: { ...p, d: s.base }, side: "left" }, { ...normal, side: "right" }];
  return [normal, { p: { ...p, base: s.base }, level: core.levelFor(scale, 0), veil: true }];
}

/** Go through the tiles of a picture on screen. `use`: "draw", "stale" (draw what is in memory,
 *  ask for nothing) or "fetch" (load only). */
function walk({ p, level, side, veil }, use, count) {
  const w = canvas.width, h = canvas.height, view = device(), q = core.query(p);
  ctx.save();
  if (side) {
    const x = Math.round(s.split * w);
    ctx.beginPath();
    if (side === "left") ctx.rect(0, 0, x, h);
    else ctx.rect(x, 0, w - x, h);
    ctx.clip();
  }
  if (veil && use === "draw") {
    ctx.fillStyle = "rgb(0 0 0 / 55%)";
    ctx.fillRect(0, 0, w, h);
  }
  for (const [x, y] of core.visibleTiles(view, w, h, level)) {
    const url = `/tile?${q}&z=${level}&x=${x}&y=${y}`;
    const e = use === "stale" ? images.get(url) : load(url);
    if (count) {
      count.total++;
      if (e?.state === "done") count.done++;
      if (e?.state === "failed") count.failed++;
    }
    if (use !== "fetch" && e?.img) ctx.drawImage(e.img, ...core.tileRect(view, w, h, level, x, y));
  }
  ctx.restore();
}

// ---------------------------------------------------------------- drawing

let scheduled = false, lastFull = null, settled = false;

function draw() {
  if (scheduled) return;
  scheduled = true;
  requestAnimationFrame(() => {
    scheduled = false;
    if (ready) paint();
  });
}

function paint() {
  const layers = layersOf(today());
  const key = JSON.stringify(layers.map(l => [l.p, l.level]));
  if (key !== wanted) {
    wanted = key;
    newGeneration();
  }
  ctx.imageSmoothingEnabled = false;
  ctx.clearRect(0, 0, canvas.width, canvas.height);
  // The last complete picture stays underneath while the new one arrives.
  if (lastFull && lastFull.key !== key) for (const l of lastFull.layers) walk(l, "stale");
  const count = { total: 0, done: 0, failed: 0 };
  for (const l of layers) walk(l, "draw", count);
  const missing = count.total - count.done - count.failed;
  settled = missing === 0;
  if (settled && !count.failed) lastFull = { key, layers: layers.filter(l => !l.veil) };
  canvas.dataset.missing = missing;

  if (s.grid) paintGrid();
  if (pin) paintPin();
  paintBar();
  $("progress").firstElementChild.style.width =
    missing ? `${Math.max(4, 100 * (count.done + count.failed) / count.total)}%` : "0";
  setProblem("tiles", count.failed && !missing
    ? `${count.failed} ${count.failed === 1 ? "tile" : "tiles"} could not be drawn.` : "");
  saveLink();
  if (settled) playOn();
}

function paintGrid() {
  const { cx, cz, scale } = device(), w = canvas.width, h = canvas.height;
  const step = core.gridStep(s.scale);
  if (!step) return;
  const lines = (size, style) => {
    ctx.strokeStyle = style;
    ctx.beginPath();
    for (let x = Math.ceil((cx - w / 2 / scale) / size) * size; (x - cx) * scale < w / 2; x += size) {
      const px = Math.round((x - cx) * scale + w / 2) + 0.5;
      ctx.moveTo(px, 0);
      ctx.lineTo(px, h);
    }
    for (let z = Math.ceil((cz - h / 2 / scale) / size) * size; (z - cz) * scale < h / 2; z += size) {
      const py = Math.round((z - cz) * scale + h / 2) + 0.5;
      ctx.moveTo(0, py);
      ctx.lineTo(w, py);
    }
    ctx.stroke();
  };
  ctx.lineWidth = 1;
  if (step === 16) lines(16, "rgb(255 255 255 / 22%)");
  lines(512, "rgb(129 140 248 / 90%)");
}

function paintPin() {
  const { cx, cz, scale } = device(), k = dpr();
  const size = Math.max(scale, 9 * k);
  const x = (pin.x + 0.5 - cx) * scale + canvas.width / 2 - size / 2;
  const y = (pin.z + 0.5 - cz) * scale + canvas.height / 2 - size / 2;
  ctx.lineWidth = 4 * k;
  ctx.strokeStyle = "#000";
  ctx.strokeRect(x, y, size, size);
  ctx.lineWidth = 2 * k;
  ctx.strokeStyle = "#fff";
  ctx.strokeRect(x, y, size, size);
}

function paintBar() {
  const { blocks, px } = core.scaleBar(s.scale);
  $("bar").firstElementChild.style.width = `${px}px`;
  $("bar").lastElementChild.textContent = `${blocks.toLocaleString("en")} ${blocks === 1 ? "block" : "blocks"}`;
}

let linkTimer = 0;
function saveLink() {
  clearTimeout(linkTimer);
  linkTimer = setTimeout(() => history.replaceState(null, "", core.writeLink(s, today())), 300);
}

// ---------------------------------------------------------------- messages

const problems = {};
let toast = "", toastTimer = 0;
function setProblem(kind, text) {
  if ((problems[kind] ?? "") === text) return;
  problems[kind] = text;
  showNotice();
}
function say(text) {
  toast = text;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { toast = ""; showNotice(); }, 2500);
  showNotice();
}
function showNotice() {
  const bad = problems.server || problems.tiles || "";
  $("notice").hidden = !toast && !bad;
  $("notice").classList.toggle("bad", !toast && Boolean(bad));
  $("noticeText").textContent = toast || bad;
  $("retry").hidden = Boolean(toast) || !problems.tiles || Boolean(problems.server);
}
function forgetFailures() {
  for (const [url, e] of images) if (e.state === "failed") images.delete(url);
  draw();
}

async function getJson(url, signal) {
  const r = await fetch(url, { signal });
  if (!r.ok) throw new Error(await r.text());
  return r.json();
}
async function copy(text, what) {
  try {
    await navigator.clipboard.writeText(text);
    say(`${what} copied`);
  } catch {
    say(`The browser did not allow copying: ${text}`);
  }
}

// ---------------------------------------------------------------- controls <-> state

function press(id, on) { $(id).setAttribute("aria-pressed", String(on)); }

/** Write the state into the controls. */
function show() {
  const layer = s.mode === "layer", cmp = comparing();
  press("modeRange", !layer);
  press("modeLayer", layer);
  $("rangeRows").hidden = layer;
  $("layerRows").hidden = !layer;
  for (const id of ["lo", "hi", "y"]) {
    $(id).value = s[id];
    if (document.activeElement !== $(id + "Num")) $(id + "Num").value = s[id];
  }
  $("ghost").checked = s.ghost;
  $("dim").value = s.dim;
  $("base").value = s.base ?? "";
  $("compareRows").hidden = !cmp;
  $("legend").hidden = s.cmp !== "overlay";
  press("cmpOverlay", s.cmp === "overlay");
  press("cmpSplit", s.cmp === "split");
  $("wipe").hidden = !cmp || s.cmp !== "split";
  $("wipe").style.left = `${s.split * 100}%`;
  if (cmp) $("wipeOld").textContent = nameOf(s.base);
  $("wipeNew").textContent = nameOf(today());
  press("grid", s.grid);
  $("day").value = at;
  $("daySelect").value = at;
  $("prevDay").disabled = at <= 0;
  $("nextDay").disabled = at >= snapshots.length - 1;
  document.title = snapshots.length ? `${nameOf(today())} · ${short(s.dim)} · Claudius` : "Claudius";
}

/** After any change of the state. */
function update() {
  show();
  draw();
  clearTimeout(changesTimer);
  changesTimer = setTimeout(findChanges, 250);
}

const box = () => dims[s.dim] ?? [0, 0, 0, 0, 0, 255];

function limitHeights(reset) {
  const [, , , , y0, y1] = box();
  for (const id of ["lo", "hi", "y"]) {
    for (const e of [$(id), $(id + "Num")]) { e.min = y0; e.max = y1; }
  }
  if (reset) {
    s.lo = y0;
    // Below the bedrock roof, which would hide everything.
    s.hi = s.dim === "minecraft:the_nether" ? Math.min(120, y1) : y1;
  }
  for (const id of ["lo", "hi", "y"]) s[id] = core.clamp(Math.round(s[id]), y0, y1);
}

function fit(regions = box().slice(0, 4), max) {
  const { width, height } = rect();
  const wide = width > 760;
  const left = wide && !$("panel").classList.contains("folded") ? 344 : 12;
  Object.assign(s, core.fitRegions(regions, width, height, [left, 12, wide && !$("card").hidden ? 344 : 12, 88], max));
}

let dimsAsked = 0;
/** Load the dimensions of the shown day. Keeps the place, unless the dimension is missing. */
async function loadDims() {
  const mine = ++dimsAsked;
  const next = await getJson("/dims?d=" + today());
  if (mine !== dimsAsked) return false;
  dims = next;
  const ids = Object.keys(dims).sort((a, b) => rank(a) - rank(b) || a.localeCompare(b));
  $("dim").replaceChildren(...ids.map(id => new Option(short(id).replaceAll("_", " "), id)));
  if (!dims[s.dim] && ids.length) {
    s.dim = ids[0];
    limitHeights(true);
    fit();
  } else {
    limitHeights(false);
  }
  return true;
}
const rank = id => ["minecraft:overworld", "minecraft:the_nether", "minecraft:the_end"].indexOf(id) + 1 || 9;

function setDay(index) {
  index = core.clamp(index, 0, snapshots.length - 1);
  if (index === at) return;
  at = index;
  update();
  if (pin) inspect();
  loadDims().then(ok => ok && update()).catch(() => {});
}

function setDim(id, place) {
  if (!dims[id]) return say(`This day has no ${short(id).replaceAll("_", " ")}`);
  s.dim = id;
  lastFull = null;
  closeCard();
  limitHeights(true);
  if (place) Object.assign(s, { cx: place.x, cz: place.z });
  else fit();
  update();
}

function setMode(mode) {
  s.mode = mode;
  if (mode !== "layer") stopPlaying("y");
  update();
  if (pin) inspect();
}

// ---------------------------------------------------------------- changed regions

let changesTimer = 0;
async function findChanges() {
  if (!comparing()) return;
  const q = core.query({ ...core.pictureOf(s, today()), base: s.base });
  if (changes.key === q) return;
  changes = { key: q, list: [], at: -1 };
  showChanges("Looking for changes…");
  try {
    const list = await getJson("/changes?" + q);
    if (changes.key !== q) return;
    changes.list = list;
    showChanges();
  } catch {
    if (changes.key !== q) return;
    changes.key = "";
    showChanges("Changes could not be listed");
  }
}
function showChanges(text) {
  const n = changes.list.length;
  $("changesText").textContent = text ?? (n === 0 ? "No changes"
    : changes.at < 0 ? `${n} changed ${n === 1 ? "region" : "regions"}` : `Region ${changes.at + 1} of ${n}`);
  $("prevChange").disabled = $("nextChange").disabled = n === 0;
}
function stepChange(by) {
  const n = changes.list.length;
  if (!comparing() || !n) return;
  changes.at = changes.at < 0 ? (by > 0 ? 0 : n - 1) : (changes.at + by + n) % n;
  const [x, z] = changes.list[changes.at];
  fit([x, z, x, z], 4);
  showChanges();
  update();
}

// ---------------------------------------------------------------- blocks

const describe = hit => hit ? short(hit.block).replaceAll("_", " ") : "Nothing";

let hoverTimer = 0, hoverRequest = null;
function hover(x, z) {
  const place = `x ${x}  z ${z}`;
  $("hover").textContent = place;
  clearTimeout(hoverTimer);
  hoverRequest?.abort();
  hoverTimer = setTimeout(async () => {
    const control = hoverRequest = new AbortController();
    const p = core.pictureOf(s, today()), xz = `&x=${x}&z=${z}`;
    try {
      const hit = await getJson(`/probe?${core.query(p)}${xz}`, control.signal);
      let text = hit ? `x ${x}  y ${hit.y}  z ${z}  ${describe(hit)}` : `${place}  nothing here`;
      if (comparing()) {
        const was = await getJson(`/probe?${core.query({ ...p, d: s.base })}${xz}`, control.signal);
        text += `  (${nameOf(s.base)}: ${was ? `${describe(was)}, y ${was.y}` : "nothing"})`;
      }
      if (!control.signal.aborted) $("hover").textContent = text;
    } catch { /* moved on, or the server is gone */ }
  }, 90);
}

let inspected = 0;
/** Fill the card with the selected column. */
async function inspect() {
  const mine = ++inspected, { x, z } = pin;
  const q = `${core.query(core.pictureOf(s, today()))}&x=${x}&z=${z}`;
  const folded = !$("card").hidden;
  $("card").hidden = false;
  if (!folded) {
    $("cardBlock").textContent = "…";
    $("cardState").textContent = "";
    $("history").replaceChildren();
  }
  draw();
  let hit, past = [];
  try {
    [hit, past] = await Promise.all([getJson("/probe?" + q), getJson("/history?" + q)]);
  } catch {
    if (mine === inspected) $("cardBlock").textContent = "Block could not be read";
    return;
  }
  if (mine !== inspected) return;
  pin.y = hit?.y;
  $("cardBlock").textContent = describe(hit);
  $("cardState").textContent = hit?.state ?? "";
  const facts = [
    ["Position", hit ? `${x} ${hit.y} ${z}` : `${x} ${z}`],
    ["Chunk", `${x >> 4} ${z >> 4}`],
    ["Region", `r.${x >> 9}.${z >> 9}.mca`],
  ];
  const gate = core.portal(s.dim, x, z);
  if (gate) facts.push([gate.dim === "minecraft:the_nether" ? "In the Nether" : "In the Overworld", `${gate.x} ${gate.z}`]);
  $("cardFacts").replaceChildren(...facts.flatMap(([k, v]) => [make("dt", k), make("dd", v)]));
  $("copyTp").disabled = !hit;
  $("viaPortal").hidden = !gate || !dims[gate.dim];
  $("viaPortal").textContent = gate?.dim === "minecraft:the_nether" ? "Show in Nether" : "Show in Overworld";
  $("history").replaceChildren(...past.toReversed().map(e => {
    const b = make("button", describe(e.hit) + (e.hit ? `, y ${e.hit.y}` : ""));
    b.prepend(make("small", "since " + nameOf(e.day)));
    b.onclick = () => setDay(snapshots.findIndex(d => d.day === e.day));
    // The entry that the shown day falls into.
    const next = past[past.indexOf(e) + 1];
    b.setAttribute("aria-pressed", String(e.day <= today() && (!next || next.day > today())));
    const li = make("li");
    li.append(b);
    return li;
  }));
}
function make(tag, text = "") {
  const e = document.createElement(tag);
  e.textContent = text;
  return e;
}
function closeCard() {
  inspected++;
  pin = null;
  $("card").hidden = true;
  draw();
}

// ---------------------------------------------------------------- playing

let playing = null;          // {kind: "day" | "y", timer}
let lastStep = 0;

function stopPlaying(kind) {
  if (!playing || (kind && playing.kind !== kind)) return;
  clearTimeout(playing.timer);
  playing = null;
  showPlaying();
}
function play(kind) {
  const same = playing?.kind === kind;
  stopPlaying();
  if (!same) {
    playing = { kind, timer: 0 };
    lastStep = performance.now();
  }
  showPlaying();
  draw();
}
function showPlaying() {
  press("playDay", playing?.kind === "day");
  press("playY", playing?.kind === "y");
  $("playDay").textContent = playing?.kind === "day" ? "Stop" : "Play";
  $("playY").textContent = playing?.kind === "y" ? "Stop" : "Play layers";
}

/** The picture is complete: load the next one behind it, then step once it is there and the time
 *  has come. Called after every drawing, so each arriving tile leads back here. */
function playOn() {
  if (!playing) return;
  const { kind } = playing;
  const [, , , , y0, y1] = box();
  const next = kind === "day" ? (at + 1) % snapshots.length : s.y >= y1 ? y0 : s.y + 1;
  const count = { total: 0, done: 0, failed: 0 };
  const y = s.y;
  if (kind === "y") s.y = next;
  for (const l of layersOf(kind === "day" ? snapshots[next].day : today())) walk(l, "fetch", count);
  s.y = y;
  if (count.done + count.failed < count.total) return;
  clearTimeout(playing.timer);
  playing.timer = setTimeout(() => {
    lastStep = performance.now();
    if (kind === "day") setDay(next);
    else {
      s.y = next;
      update();
    }
  }, Math.max(0, lastStep + +$("speed").value - performance.now()));
}

// ---------------------------------------------------------------- pointer and keys

const pointers = new Map();  // id -> {x, y}
let moved = 0;
canvas.addEventListener("pointerdown", e => {
  if (e.button !== 0) return;
  if (!pointers.size) moved = 0;
  pointers.set(e.pointerId, { x: e.clientX, y: e.clientY });
  canvas.setPointerCapture(e.pointerId);
});
canvas.addEventListener("pointermove", e => {
  const { width, height } = rect();
  const p = pointers.get(e.pointerId);
  if (!p) {
    const b = core.blockAt(s, width, height, e.clientX, e.clientY);
    return hover(b.x, b.z);
  }
  const spread = () => {
    const [a, b] = [...pointers.values()];
    return b ? { d: Math.hypot(a.x - b.x, a.y - b.y), x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 } : { d: 0, ...a };
  };
  const before = spread();
  moved += Math.hypot(e.clientX - p.x, e.clientY - p.y);
  p.x = e.clientX;
  p.y = e.clientY;
  const after = spread();
  if (moved < 4) return;
  canvas.classList.add("drag");
  s.cx -= (after.x - before.x) / s.scale;
  s.cz -= (after.y - before.y) / s.scale;
  if (before.d > 0 && after.d > 0)
    Object.assign(s, core.zoomAt(s, width, height, after.x, after.y, after.d / before.d));
  draw();
});
function release(e) {
  const known = pointers.delete(e.pointerId);
  if (!pointers.size) canvas.classList.remove("drag");
  if (!known || pointers.size || moved >= 4 || e.type !== "pointerup") return;
  const { width, height } = rect();
  pin = core.blockAt(s, width, height, e.clientX, e.clientY);
  inspect();
}
canvas.addEventListener("pointerup", release);
canvas.addEventListener("pointercancel", release);
canvas.addEventListener("wheel", e => {
  e.preventDefault();
  const { width, height } = rect();
  const px = e.deltaY * (e.deltaMode === 1 ? 33 : e.deltaMode === 2 ? height : 1);
  Object.assign(s, core.zoomAt(s, width, height, e.clientX, e.clientY, Math.exp(-px * 0.002)));
  draw();
}, { passive: false });

const wipeTo = x => {
  s.split = core.clamp(x, 0.02, 0.98);
  show();
  draw();
};
$("wipe").addEventListener("pointerdown", e => $("wipe").setPointerCapture(e.pointerId));
$("wipe").addEventListener("pointermove", e => {
  if ($("wipe").hasPointerCapture(e.pointerId)) wipeTo(e.clientX / rect().width);
});

function zoom(factor) {
  const { width, height } = rect();
  Object.assign(s, core.zoomAt(s, width, height, width / 2, height / 2, factor));
  draw();
}
function move(dx, dz, fast) {
  const px = fast ? 400 : 100;
  s.cx += dx * px / s.scale;
  s.cz += dz * px / s.scale;
  draw();
}
function stepLayer(by) {
  if (s.mode !== "layer") return;
  s.y += by;
  limitHeights(false);
  update();
}
const KEYS = {
  "+": () => zoom(1.5), "=": () => zoom(1.5), "-": () => zoom(1 / 1.5),
  "[": () => setDay(at - 1), "]": () => setDay(at + 1),
  PageUp: () => stepLayer(1), PageDown: () => stepLayer(-1),
  " ": () => play("day"),
  l: () => setMode(s.mode === "layer" ? "range" : "layer"),
  n: e => stepChange(e.shiftKey ? -1 : 1),
  f: () => $("fit").click(), g: () => $("grid").click(), c: () => $("link").click(),
  s: () => $("save").click(), h: () => $("fold").click(),
  "?": () => $("keys").showModal(),
  Escape: closeCard,
};
const ARROWS = { ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1] };
addEventListener("keydown", e => {
  if (e.ctrlKey || e.metaKey || e.altKey || $("keys").open) return;
  if (e.target === $("wipe") && ["ArrowLeft", "ArrowRight"].includes(e.key)) {
    e.preventDefault();
    return wipeTo(s.split + (e.key === "ArrowLeft" ? -0.02 : 0.02));
  }
  const typing = e.target.matches("input, select");
  if (typing && e.key !== "Escape") return;
  if (e.target.matches("button") && [" ", "Enter"].includes(e.key)) return;
  const arrow = ARROWS[e.key];
  const act = KEYS[e.key.length === 1 ? e.key.toLowerCase() : e.key];
  if (!arrow && !act) return;
  e.preventDefault();
  if (arrow) move(...arrow, e.shiftKey);
  else act(e);
});

// ---------------------------------------------------------------- wiring

// A menu used with the mouse gives the keyboard back to the map: with the menu still active, N would
// pick "Nothing" instead of going to the next changed region.
for (const menu of document.querySelectorAll("select")) {
  menu.addEventListener("change", () => {
    if (!menu.matches(":focus-visible")) menu.blur();
  });
}

for (const id of ["lo", "hi", "y"]) {
  const set = value => {
    s[id] = +value;
    limitHeights(false);
    // The two ends push each other along.
    if (id === "lo") s.hi = Math.max(s.hi, s.lo);
    if (id === "hi") s.lo = Math.min(s.lo, s.hi);
    update();
  };
  $(id).addEventListener("input", e => set(e.target.value));
  $(id + "Num").addEventListener("change", e => {
    if (e.target.value !== "") set(e.target.value);
    e.target.value = s[id];
  });
}
$("modeRange").onclick = () => setMode("range");
$("modeLayer").onclick = () => setMode("layer");
$("ghost").onchange = e => { s.ghost = e.target.checked; update(); };
$("dim").onchange = e => setDim(e.target.value);
$("base").onchange = e => { s.base = e.target.value === "" ? null : +e.target.value; update(); };
$("cmpOverlay").onclick = () => { s.cmp = "overlay"; update(); };
$("cmpSplit").onclick = () => { s.cmp = "split"; update(); };
$("prevChange").onclick = () => stepChange(-1);
$("nextChange").onclick = () => stepChange(1);
$("day").addEventListener("input", e => setDay(+e.target.value));
$("daySelect").onchange = e => setDay(+e.target.value);
$("prevDay").onclick = () => setDay(at - 1);
$("nextDay").onclick = () => setDay(at + 1);
$("playDay").onclick = () => play("day");
$("playY").onclick = () => play("y");
$("fit").onclick = () => { fit(); draw(); };
$("grid").onclick = () => { s.grid = !s.grid; update(); };
$("link").onclick = () => copy(new URL(core.writeLink(s, today()), location.href).href, "Link");
$("save").onclick = () => canvas.toBlob(blob => {
  const a = make("a");
  a.href = URL.createObjectURL(blob);
  a.download = `${nameOf(today())}_${short(s.dim)}_${Math.round(s.cx)}_${Math.round(s.cz)}.png`.replace(/[^\w.-]+/g, "_");
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 10_000);
});
$("goForm").onsubmit = e => {
  e.preventDefault();
  const place = core.parsePlace($("go").value);
  $("goError").hidden = Boolean(place);
  if (!place) return;
  Object.assign(s, { cx: place.x + 0.5, cz: place.z + 0.5, scale: Math.max(s.scale, 2) });
  pin = { x: Math.floor(place.x), z: Math.floor(place.z) };
  inspect();
};
$("fold").onclick = () => {
  const folded = $("panel").classList.toggle("folded");
  $("settings").hidden = folded;
  $("fold").setAttribute("aria-expanded", String(!folded));
  $("fold").textContent = folded ? "Settings" : "Hide";
};
$("help").onclick = () => $("keys").showModal();
$("keysClose").onclick = () => $("keys").close();
$("cardClose").onclick = closeCard;
$("copyTp").onclick = () => copy(`/tp @s ${pin.x} ${pin.y + 1} ${pin.z}`, "Command");
$("copyPos").onclick = () => copy([pin.x, pin.y, pin.z].filter(v => v !== undefined).join(" "), "Position");
$("viaPortal").onclick = () => {
  const gate = core.portal(s.dim, pin.x, pin.z);
  setDim(gate.dim, gate);
};
$("retry").onclick = forgetFailures;

new ResizeObserver(() => {
  const { width, height } = rect(), k = dpr();
  canvas.width = Math.round(width * k);
  canvas.height = Math.round(height * k);
  draw();
}).observe(canvas);

// ---------------------------------------------------------------- days

function fillDays() {
  const label = d => d.snapshot + (d.errors ? ` (${d.errors} damaged)` : "");
  $("day").max = Math.max(0, snapshots.length - 1);
  $("daySelect").replaceChildren(...snapshots.map((d, i) => new Option(label(d), i)));
  $("base").replaceChildren(new Option("Nothing", ""), ...snapshots.map(d => new Option(label(d), d.day)));
}

/** Days are added while worlds are being archived. A stored day never changes, so everything
 *  already loaded stays valid. */
async function follow() {
  try {
    const next = await getJson("/snapshots");
    if (problems.server) {
      setProblem("server", "");
      forgetFailures();
    }
    if (next.length === snapshots.length && next.every((d, i) => d.day === snapshots[i].day)) return;
    const day = today(), newest = at === snapshots.length - 1;
    snapshots = next;
    fillDays();
    at = Math.max(0, snapshots.findIndex(d => d.day === day));
    if (newest && !playing) setDay(snapshots.length - 1);
    update();
  } catch {
    setProblem("server", "The map server is not answering. Is it still running?");
  }
}

async function start() {
  try {
    snapshots = await getJson("/snapshots");
    at = snapshots.findIndex(d => d.day === link.day);
    if (at < 0) at = snapshots.length - 1;
    if (!snapshots.some(d => d.day === s.base)) s.base = null;
    fillDays();
    const asked = s.dim;
    await loadDims();
    if (link.lo === undefined && link.hi === undefined) limitHeights(true);
    if (link.cx === undefined || link.cz === undefined || s.dim !== asked) fit();
    ready = true;
    setProblem("server", "");
    update();
    setInterval(follow, POLL_MS);
  } catch {
    setProblem("server", "The map server is not answering. Is it still running?");
    setTimeout(start, POLL_MS);
  }
}
if (matchMedia("(max-width: 760px)").matches) $("fold").click();
start();
