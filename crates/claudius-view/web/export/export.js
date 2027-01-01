// The offline map: MAP (data.js) lists for every day which tiles changed. The map arithmetic is
// core.js. Opened from disk, so no modules and no fetch.
"use strict";

const canvas = document.getElementById("map"), ctx = canvas.getContext("2d");
const $ = id => document.getElementById(id);
const days = MAP.days;
const [x0, z0, x1, z1] = MAP.area;

let view = { cx: (x0 + x1) / 2, cz: (z0 + z1) / 2, scale: 1 };
let index = 0;                // shown day
let tiles = new Map();        // "z/x/y" -> picture name on that day
let applied = -1;             // days[0..=applied] are in `tiles`
let playing = null;
const images = new Map();     // name -> Image

function seek(to) {
  if (to < applied) { tiles = new Map(); applied = -1; }
  while (applied < to) {
    const set = days[++applied].set;
    for (const key in set) {
      if (set[key] === null) tiles.delete(key);
      else tiles.set(key, set[key]);
    }
  }
}

function image(name) {
  let img = images.get(name);
  if (!img) {
    // Keep what was used last.
    if (images.size > 900) images.delete(images.keys().next().value);
    img = new Image();
    img.onload = draw;
    img.src = `tiles/${name.slice(0, 2)}/${name}.png`;
  } else images.delete(name);
  images.set(name, img);
  return img;
}

const levelNow = () =>
  clamp(Math.ceil(Math.log2(view.scale * devicePixelRatio) - 0.25), MAP.bottom, MAP.top);

let scheduled = false;
function draw() {
  if (scheduled) return;
  scheduled = true;
  requestAnimationFrame(() => {
    scheduled = false;
    paint();
  });
}

function paint() {
  const w = canvas.width, h = canvas.height, k = devicePixelRatio;
  const device = { cx: view.cx, cz: view.cz, scale: view.scale * k };
  ctx.clearRect(0, 0, w, h);
  ctx.imageSmoothingEnabled = false;
  const level = levelNow();
  for (const [x, y] of visibleTiles(device, w, h, level)) {
    const name = tiles.get(`${level}/${x}/${y}`);
    if (!name) continue;
    const img = image(name);
    if (img.complete && img.naturalWidth) ctx.drawImage(img, ...tileRect(device, w, h, level, x, y));
  }
}

function show(i) {
  index = clamp(i, 0, days.length - 1);
  seek(index);
  $("slider").value = index;
  $("day").textContent = `Day ${days[index].day} (${index + 1}/${days.length})`;
  $("day").title = days[index].name;
  draw();
}

/** All tiles of the shown level and day are loaded, so playing may go on. */
function ready() {
  const w = canvas.width, h = canvas.height;
  const device = { cx: view.cx, cz: view.cz, scale: view.scale * devicePixelRatio };
  const level = levelNow();
  return visibleTiles(device, w, h, level).every(([x, y]) => {
    const name = tiles.get(`${level}/${x}/${y}`);
    return !name || image(name).complete;
  });
}

function stop() {
  clearInterval(playing);
  playing = null;
  $("play").textContent = "Play";
}

function play() {
  if (playing) return stop();
  if (index === days.length - 1) show(0);
  $("play").textContent = "Pause";
  playing = setInterval(() => {
    if (!ready()) return;
    if (index === days.length - 1) return stop();
    show(index + 1);
  }, 1000 / +$("speed").value);
}

function fit() {
  const w = canvas.clientWidth, h = canvas.clientHeight, foot = $("bar").offsetHeight;
  view = {
    cx: (x0 + x1) / 2,
    cz: (z0 + z1) / 2,
    scale: clamp(Math.min(w / (x1 - x0), (h - foot) / (z1 - z0)), MIN_SCALE, MAX_SCALE),
  };
  view.cz += foot / 2 / view.scale;
  draw();
}

function resize() {
  canvas.width = Math.round(canvas.clientWidth * devicePixelRatio);
  canvas.height = Math.round(canvas.clientHeight * devicePixelRatio);
  draw();
}

let last = null;
canvas.addEventListener("pointerdown", e => {
  last = [e.clientX, e.clientY];
  canvas.setPointerCapture(e.pointerId);
  canvas.classList.add("drag");
});
canvas.addEventListener("pointermove", e => {
  const at = blockAt(view, canvas.clientWidth, canvas.clientHeight, e.clientX, e.clientY);
  $("at").textContent = `x ${at.x}  z ${at.z}`;
  if (!last) return;
  view.cx -= (e.clientX - last[0]) / view.scale;
  view.cz -= (e.clientY - last[1]) / view.scale;
  last = [e.clientX, e.clientY];
  draw();
});
for (const end of ["pointerup", "pointercancel"])
  canvas.addEventListener(end, () => { last = null; canvas.classList.remove("drag"); });
canvas.addEventListener("wheel", e => {
  e.preventDefault();
  view = zoomAt(view, canvas.clientWidth, canvas.clientHeight, e.clientX, e.clientY,
    Math.exp(-e.deltaY * 0.0015));
  draw();
}, { passive: false });

$("slider").max = days.length - 1;
$("slider").oninput = e => { stop(); show(+e.target.value); };
$("play").onclick = play;
$("speed").onchange = () => { if (playing) { stop(); play(); } };
$("fit").onclick = fit;
addEventListener("keydown", e => {
  if (e.key === " ") { e.preventDefault(); play(); }
  if (e.key === "ArrowLeft") { stop(); show(index - 1); }
  if (e.key === "ArrowRight") { stop(); show(index + 1); }
});
addEventListener("resize", resize);

if (days.length) {
  resize();
  show(days.length - 1);
  fit();
} else $("day").textContent = "Nothing on the map in this selection";
