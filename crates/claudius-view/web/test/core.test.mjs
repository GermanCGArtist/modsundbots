import test from "node:test";
import assert from "node:assert/strict";
import * as c from "../core.js";

const near = (a, b) => assert.ok(Math.abs(a - b) < 1e-6, `${a} is not ${b}`);

test("levels: textured when close, none at 1, halves when far", () => {
  assert.equal(c.levelFor(16), 4);
  assert.equal(c.levelFor(32), 4);
  assert.equal(c.levelFor(4), 2);
  assert.equal(c.levelFor(2), 0);
  assert.equal(c.levelFor(1), 0);
  assert.equal(c.levelFor(0.5), -1);
  assert.equal(c.levelFor(1 / 1024), -7);
  assert.equal(c.levelFor(16, 0), 0);
  for (let s = 1 / 256; s < 64; s *= 1.07) assert.notEqual(c.levelFor(s), 1);
});

test("visible tiles cover the screen without gaps, middle first", () => {
  const view = { cx: -100, cz: 700, scale: 0.7 }, w = 1000, h = 800;
  const list = c.visibleTiles(view, w, h, 0);
  assert.deepEqual(list[0], [-1, 1]);
  const rects = list.map(([x, y]) => c.tileRect(view, w, h, 0, x, y));
  assert.ok(Math.min(...rects.map(r => r[0])) <= 0 && Math.max(...rects.map(r => r[0] + r[2])) >= w);
  assert.ok(Math.min(...rects.map(r => r[1])) <= 0 && Math.max(...rects.map(r => r[1] + r[3])) >= h);
  const [ax, , aw] = c.tileRect(view, w, h, 0, -1, 1), [bx] = c.tileRect(view, w, h, 0, 0, 1);
  assert.equal(ax + aw, bx);
});

test("zooming keeps the block under the pointer", () => {
  let view = { cx: 10, cz: -20, scale: 1 };
  const before = c.blockAt(view, 800, 600, 123.5, 456.5);
  view = c.zoomAt(view, 800, 600, 123.5, 456.5, 3);
  assert.equal(view.scale, 3);
  assert.deepEqual(c.blockAt(view, 800, 600, 123.5, 456.5), before);
  assert.equal(c.zoomAt(view, 800, 600, 0, 0, 1e9).scale, c.MAX_SCALE);
});

test("fitting centres the map in the free part of the screen", () => {
  const v = c.fitRegions([-1, -1, 0, 0], 1300, 1000, [300, 0, 0, 0]);
  near(v.scale, 1000 / 1024);
  near((0 - v.cx) * v.scale + 650, 800); // block 0 sits in the middle of 300..1300
  near(v.cz, 0);
});

test("places", () => {
  assert.deepEqual(c.parsePlace("12 -30"), { x: 12, z: -30 });
  assert.deepEqual(c.parsePlace(" 12, 64, -30.5 "), { x: 12, z: -30.5 });
  assert.deepEqual(c.parsePlace("/tp @s 1 2 3"), { x: 1, z: 3 });
  for (const bad of ["", "1", "a b", "1 2 3 4", "~ ~ ~", "1e9 0", "99999999 0"])
    assert.equal(c.parsePlace(bad), null, bad);
});

test("portals", () => {
  assert.deepEqual(c.portal("minecraft:overworld", -9, 80), { dim: "minecraft:the_nether", x: -2, z: 10 });
  assert.deepEqual(c.portal("minecraft:the_nether", -2, 10), { dim: "minecraft:overworld", x: -16, z: 80 });
  assert.equal(c.portal("minecraft:the_end", 1, 1), null);
});

test("grid and scale bar", () => {
  assert.equal(c.gridStep(1), 16);
  assert.equal(c.gridStep(0.1), 512);
  assert.equal(c.gridStep(0.01), 0);
  for (let s = c.MIN_SCALE; s <= c.MAX_SCALE; s *= 1.3) {
    const b = c.scaleBar(s);
    assert.ok(b.px <= 120 && b.px > 30, `${s}: ${b.px}`);
  }
});

const state = {
  dim: "minecraft:the_nether", mode: "range", lo: 0, hi: 120, y: 40, ghost: true, grid: false,
  base: null, cmp: "overlay", cx: 10.4, cz: -3.6, scale: 0.123456,
};

test("a picture never has its heights upside down", () => {
  assert.deepEqual(c.pictureOf({ ...state, lo: 90, hi: 10 }, 7),
    { d: 7, dim: state.dim, lo: 10, hi: 90, g: 0 });
  assert.deepEqual(c.pictureOf({ ...state, mode: "layer" }, 7),
    { d: 7, dim: state.dim, lo: 40, hi: 40, g: 1 });
});

test("links survive the round trip", () => {
  assert.deepEqual(c.readLink(c.writeLink(state, 7)), {
    day: 7, dim: state.dim, mode: "range", lo: 0, hi: 120, cx: 10, cz: -4, scale: 0.1235,
  });
  const layer = { ...state, mode: "layer", ghost: false, base: 3, cmp: "split", grid: true };
  assert.deepEqual(c.readLink(c.writeLink(layer, 7)), {
    day: 7, dim: state.dim, mode: "layer", y: 40, ghost: false, base: 3, cmp: "split", grid: true,
    cx: 10, cz: -4, scale: 0.1235,
  });
});

test("links with nonsense keep the defaults", () => {
  assert.deepEqual(c.readLink("?d=x&scale=&mode=up&cmp=1&cx=NaN"), {});
  assert.equal(c.readLink("?scale=1000").scale, c.MAX_SCALE);
});
