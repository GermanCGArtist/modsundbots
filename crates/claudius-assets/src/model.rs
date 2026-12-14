//! Block model geometry for the textured style (backlog A2/A3): the parts of a block state are
//! rotated like the game does (`x`, `y`, `uvlock`) and looked at from one of the six sides. The
//! result is a small RGBA sprite per side: what a map or a slice sees of a piston facing up, a
//! lying log, a stair, a rail curve.
//!
//! Pure geometry: no block names, no files. Element rotations by other angles than the block's
//! quarter turns (the 45 degree planes of plants) are ignored.

use crate::engine::{composite, Rgba};
use crate::jar::TexStats;
use std::rc::Rc;

/// A side of a block, in the game's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dir {
    Down = 0,
    Up = 1,
    North = 2,
    South = 3,
    West = 4,
    East = 5,
}

impl Dir {
    pub const ALL: [Dir; 6] = [
        Dir::Down,
        Dir::Up,
        Dir::North,
        Dir::South,
        Dir::West,
        Dir::East,
    ];

    pub fn from_name(s: &str) -> Option<Dir> {
        Some(match s {
            "down" => Dir::Down,
            "up" => Dir::Up,
            "north" => Dir::North,
            "south" => Dir::South,
            "west" => Dir::West,
            "east" => Dir::East,
            _ => return None,
        })
    }

    /// One quarter turn of the block's `x` rotation: north -> down -> south -> up -> north.
    fn turn_x(self) -> Dir {
        match self {
            Dir::North => Dir::Down,
            Dir::Down => Dir::South,
            Dir::South => Dir::Up,
            Dir::Up => Dir::North,
            d => d,
        }
    }

    /// One quarter turn of the `y` rotation, clockwise seen from above: north -> east -> south -> west.
    fn turn_y(self) -> Dir {
        match self {
            Dir::North => Dir::East,
            Dir::East => Dir::South,
            Dir::South => Dir::West,
            Dir::West => Dir::North,
            d => d,
        }
    }

    /// Where this side ends up after the block rotation `x` then `y` (degrees).
    pub fn rotated(self, x: u16, y: u16) -> Dir {
        let mut d = self;
        for _ in 0..(x / 90) % 4 {
            d = d.turn_x();
        }
        for _ in 0..(y / 90) % 4 {
            d = d.turn_y();
        }
        d
    }
}

/// Image axes of a side: `(s axis, s sign, t axis, t sign, normal axis, normal sign)`, axes
/// 0/1/2 = x/y/z. `s` runs to the right and `t` down in the unrotated texture of that face (the
/// game's convention), so a top view has north at the top and east at the right.
fn axes(d: Dir) -> (usize, f32, usize, f32, usize, f32) {
    match d {
        Dir::Up => (0, 1.0, 2, 1.0, 1, 1.0),
        Dir::Down => (0, 1.0, 2, -1.0, 1, -1.0),
        Dir::North => (0, -1.0, 1, -1.0, 2, -1.0),
        Dir::South => (0, 1.0, 1, -1.0, 2, 1.0),
        Dir::West => (2, 1.0, 1, -1.0, 0, -1.0),
        Dir::East => (2, -1.0, 1, -1.0, 0, 1.0),
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ElFace {
    /// Index into [`Part::tex`].
    pub(crate) tex: usize,
    /// `[u0, v0, u1, v1]` in texture units 0..=16; `None` = derived from the element's extent.
    pub(crate) uv: Option<[f32; 4]>,
    /// Clockwise rotation of the texture on the face: 0, 90, 180, 270.
    pub(crate) rotation: u16,
    pub(crate) tint: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Element {
    pub(crate) from: [f32; 3],
    pub(crate) to: [f32; 3],
    pub(crate) faces: [Option<ElFace>; 6],
}

/// The elements of one model file and the textures they use.
pub(crate) struct ModelData {
    pub(crate) elements: Vec<Element>,
    pub(crate) tex: Vec<Rc<TexStats>>,
}

/// One model of a block state with its block rotation.
#[derive(Clone)]
pub(crate) struct Part {
    pub(crate) model: Rc<ModelData>,
    pub(crate) x: u16,
    pub(crate) y: u16,
    pub(crate) uvlock: bool,
}

/// What one side of a block looks like.
pub(crate) struct Sprite {
    pub(crate) size: usize,
    /// Straight alpha; 0 where the model does not cover the pixel.
    pub(crate) rgba: Vec<[u8; 4]>,
    /// Every visible texel comes from a tinted face (the biome colour multiplies the sprite).
    pub(crate) tinted: bool,
}

fn turn_point_x(c: [f32; 3]) -> [f32; 3] {
    [c[0], c[2], -c[1]]
}
fn turn_point_y(c: [f32; 3]) -> [f32; 3] {
    [-c[2], c[1], c[0]]
}
fn unturn_point_x(c: [f32; 3]) -> [f32; 3] {
    [c[0], -c[2], c[1]]
}
fn unturn_point_y(c: [f32; 3]) -> [f32; 3] {
    [c[2], c[1], -c[0]]
}

/// A point of the model (0..16 per axis) after the block rotation.
fn rotate_point(p: [f32; 3], x: u16, y: u16) -> [f32; 3] {
    let mut c = [p[0] - 8.0, p[1] - 8.0, p[2] - 8.0];
    for _ in 0..(x / 90) % 4 {
        c = turn_point_x(c);
    }
    for _ in 0..(y / 90) % 4 {
        c = turn_point_y(c);
    }
    [c[0] + 8.0, c[1] + 8.0, c[2] + 8.0]
}

/// The inverse of [`rotate_point`].
fn unrotate_point(p: [f32; 3], x: u16, y: u16) -> [f32; 3] {
    let mut c = [p[0] - 8.0, p[1] - 8.0, p[2] - 8.0];
    for _ in 0..(y / 90) % 4 {
        c = unturn_point_y(c);
    }
    for _ in 0..(x / 90) % 4 {
        c = unturn_point_x(c);
    }
    [c[0] + 8.0, c[1] + 8.0, c[2] + 8.0]
}

/// Box of an element after the block rotation.
fn rotated_box(e: &Element, x: u16, y: u16) -> ([f32; 3], [f32; 3]) {
    let a = rotate_point(e.from, x, y);
    let b = rotate_point(e.to, x, y);
    (
        [a[0].min(b[0]), a[1].min(b[1]), a[2].min(b[2])],
        [a[0].max(b[0]), a[1].max(b[1]), a[2].max(b[2])],
    )
}

/// Where the upright planes of a plant model (no thickness along x or z) stand, after the block
/// rotation: `(plane lies along x, its position on the other axis, from, to)` in 0..16. `None`
/// if some element is not such a plane.
pub(crate) fn plane_footprints(parts: &[Part]) -> Option<Vec<(bool, f32, f32, f32)>> {
    let mut out = Vec::new();
    for p in parts {
        for e in &p.model.elements {
            let (lo, hi) = rotated_box(e, p.x, p.y);
            if (hi[2] - lo[2]).abs() < 1e-3 {
                out.push((true, lo[2], lo[0], hi[0]));
            } else if (hi[0] - lo[0]).abs() < 1e-3 {
                out.push((false, lo[0], lo[2], hi[2]));
            } else {
                return None;
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Position inside the face `d` of the box `from..to`, 0..1 along the face's s and t axes.
fn face_st(d: Dir, p: [f32; 3], from: [f32; 3], to: [f32; 3]) -> (f32, f32) {
    let (sa, ss, ta, ts, _, _) = axes(d);
    let along = |a: usize, sign: f32| {
        let len = to[a] - from[a];
        if len <= 0.0 {
            0.0
        } else if sign > 0.0 {
            (p[a] - from[a]) / len
        } else {
            (to[a] - p[a]) / len
        }
    };
    (along(sa, ss), along(ta, ts))
}

/// The game's default uv of face `d` of the box `from..to`.
fn default_uv(d: Dir, from: [f32; 3], to: [f32; 3]) -> [f32; 4] {
    let (sa, ss, ta, ts, _, _) = axes(d);
    let range = |a: usize, sign: f32| {
        if sign > 0.0 {
            (from[a], to[a])
        } else {
            (16.0 - to[a], 16.0 - from[a])
        }
    };
    let (u0, u1) = range(sa, ss);
    let (v0, v1) = range(ta, ts);
    [u0, v0, u1, v1]
}

/// Turn a position on a face by the face's texture rotation (clockwise).
fn rotate_st(s: f32, t: f32, rotation: u16) -> (f32, f32) {
    match rotation % 360 {
        90 => (t, 1.0 - s),
        180 => (1.0 - s, 1.0 - t),
        270 => (1.0 - t, s),
        _ => (s, t),
    }
}

struct Layer {
    /// Distance towards the viewer (bigger = nearer).
    toward: f32,
    order: (usize, usize),
    rgba: [u8; 4],
    tint: bool,
}

fn texel(t: &TexStats, u: f32, v: f32) -> [u8; 4] {
    let n = t.size;
    let ix = ((u / 16.0 * n as f32).floor().max(0.0) as usize).min(n - 1);
    let iy = ((v / 16.0 * n as f32).floor().max(0.0) as usize).min(n - 1);
    t.rgba[iy * n + ix]
}

/// Layers hit by the ray through the centre of pixel (`s`, `t`) when looking at side `view`,
/// unsorted.
fn hits(parts: &[Part], view: Dir, s: f32, t: f32, out: &mut Vec<Layer>) {
    let (sa, ss, ta, ts, na, ns) = axes(view);
    let at = |frac: f32, sign: f32| {
        if sign > 0.0 {
            frac * 16.0
        } else {
            16.0 - frac * 16.0
        }
    };
    let (cs, ct) = (at(s, ss), at(t, ts));
    for (pi, part) in parts.iter().enumerate() {
        // the side of the unrotated model that is turned towards the viewer
        let Some(orig) = Dir::ALL
            .into_iter()
            .find(|d| d.rotated(part.x, part.y) == view)
        else {
            continue;
        };
        for (ei, el) in part.model.elements.iter().enumerate() {
            let Some(face) = &el.faces[orig as usize] else {
                continue;
            };
            let Some(tex) = part.model.tex.get(face.tex) else {
                continue;
            };
            let (lo, hi) = rotated_box(el, part.x, part.y);
            if cs < lo[sa] || cs >= hi[sa] || ct < lo[ta] || ct >= hi[ta] {
                continue;
            }
            let plane = if ns > 0.0 { hi[na] } else { lo[na] };
            let mut p = [0.0; 3];
            p[sa] = cs;
            p[ta] = ct;
            p[na] = plane;
            let (u, v) = if part.uvlock {
                // the texture stays put in the world: read it as if nothing were rotated
                let (fs, ft) = face_st(view, p, lo, hi);
                let [u0, v0, u1, v1] = default_uv(view, lo, hi);
                (u0 + (u1 - u0) * fs, v0 + (v1 - v0) * ft)
            } else {
                let p0 = unrotate_point(p, part.x, part.y);
                let (fs, ft) = face_st(orig, p0, el.from, el.to);
                let (fs, ft) = rotate_st(fs, ft, face.rotation);
                let [u0, v0, u1, v1] = face.uv.unwrap_or_else(|| default_uv(orig, el.from, el.to));
                (u0 + (u1 - u0) * fs, v0 + (v1 - v0) * ft)
            };
            let rgba = texel(tex, u, v);
            if rgba[3] == 0 {
                continue;
            }
            out.push(Layer {
                toward: ns * plane,
                order: (pi, ei),
                rgba,
                tint: face.tint,
            });
        }
    }
}

/// Side length of the sprite: the finest texture a visible face uses (at least 16, at most 128).
fn sprite_size(parts: &[Part], view: Dir) -> usize {
    let mut n = 16;
    for part in parts {
        let Some(orig) = Dir::ALL
            .into_iter()
            .find(|d| d.rotated(part.x, part.y) == view)
        else {
            continue;
        };
        for el in &part.model.elements {
            if let Some(f) = &el.faces[orig as usize] {
                if let Some(t) = part.model.tex.get(f.tex) {
                    n = n.max(t.size);
                }
            }
        }
    }
    n.min(128)
}

/// Look at the block state `parts` from side `view`. `bake` is the colour a tinted face is
/// multiplied with when tinted and untinted faces show in the same sprite (then the sprite is
/// not tinted again). `None` if nothing at all is visible from that side.
pub(crate) fn render_side(parts: &[Part], view: Dir, bake: [u8; 3]) -> Option<Sprite> {
    let n = sprite_size(parts, view);
    let mut per_pixel: Vec<Vec<([u8; 4], bool)>> = Vec::with_capacity(n * n);
    let mut scratch = Vec::new();
    let (mut tinted, mut plain) = (false, false);
    for row in 0..n {
        for col in 0..n {
            scratch.clear();
            hits(
                parts,
                view,
                (col as f32 + 0.5) / n as f32,
                (row as f32 + 0.5) / n as f32,
                &mut scratch,
            );
            // nearest first; of equal depth the later element is drawn on top
            scratch.sort_by(|a, b| b.toward.total_cmp(&a.toward).then(b.order.cmp(&a.order)));
            let mut stack = Vec::new();
            let mut alpha = 0.0f32;
            for l in &scratch {
                stack.push((l.rgba, l.tint));
                if l.tint {
                    tinted = true;
                } else {
                    plain = true;
                }
                alpha += (1.0 - alpha) * l.rgba[3] as f32 / 255.0;
                if alpha >= 0.999 {
                    break;
                }
            }
            per_pixel.push(stack);
        }
    }
    if per_pixel.iter().all(Vec::is_empty) {
        return None;
    }
    let mixed = tinted && plain;
    let rgba = per_pixel
        .iter()
        .map(|stack| {
            let layers = stack.iter().map(|&([r, g, b, a], tint)| -> Rgba {
                let (r, g, b) = if mixed && tint {
                    let m = |c: u8, f: u8| (c as u32 * f as u32 / 255) as f32;
                    (m(r, bake[0]), m(g, bake[1]), m(b, bake[2]))
                } else {
                    (r as f32, g as f32, b as f32)
                };
                [r, g, b, a as f32 / 255.0]
            });
            let c = composite(layers);
            [
                (c[0] + 0.5).floor().clamp(0.0, 255.0) as u8,
                (c[1] + 0.5).floor().clamp(0.0, 255.0) as u8,
                (c[2] + 0.5).floor().clamp(0.0, 255.0) as u8,
                (c[3] * 255.0 + 0.5).floor().clamp(0.0, 255.0) as u8,
            ]
        })
        .collect();
    Some(Sprite {
        size: n,
        rgba,
        tinted: tinted && !mixed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 2x2 texture with four different opaque colours (red, green / blue, white).
    fn quad() -> Rc<TexStats> {
        Rc::new(TexStats {
            size: 2,
            rgba: vec![
                [255, 0, 0, 255],
                [0, 255, 0, 255],
                [0, 0, 255, 255],
                [255, 255, 255, 255],
            ],
            color: [128, 128, 128],
            coverage: 1.0,
        })
    }

    fn face(tex: usize) -> Option<ElFace> {
        Some(ElFace {
            tex,
            uv: None,
            rotation: 0,
            tint: false,
        })
    }

    fn cube(from: [f32; 3], to: [f32; 3]) -> Element {
        Element {
            from,
            to,
            faces: [face(0), face(0), face(0), face(0), face(0), face(0)],
        }
    }

    fn part(elements: Vec<Element>, x: u16, y: u16) -> Part {
        Part {
            model: Rc::new(ModelData {
                elements,
                tex: vec![quad()],
            }),
            x,
            y,
            uvlock: false,
        }
    }

    fn pixel(s: &Sprite, col: usize, row: usize) -> [u8; 4] {
        s.rgba[row * s.size + col]
    }

    #[test]
    fn the_block_rotation_turns_the_sides_like_the_blockstates_say() {
        // piston: facing=down is x 90, facing=up is x 270, facing=east is y 90, facing=west y 270
        assert_eq!(Dir::North.rotated(90, 0), Dir::Down);
        assert_eq!(Dir::North.rotated(270, 0), Dir::Up);
        assert_eq!(Dir::North.rotated(0, 90), Dir::East);
        assert_eq!(Dir::North.rotated(0, 270), Dir::West);
        assert_eq!(Dir::North.rotated(0, 180), Dir::South);
        assert_eq!(Dir::Up.rotated(0, 90), Dir::Up);
        assert_eq!(Dir::East.rotated(90, 0), Dir::East);
        // x is applied before y
        assert_eq!(Dir::North.rotated(90, 90), Dir::Down);
        assert_eq!(Dir::Up.rotated(90, 90), Dir::East);
    }

    #[test]
    fn points_and_sides_turn_the_same_way() {
        for d in Dir::ALL {
            for (x, y) in [(0, 0), (90, 0), (270, 0), (0, 90), (90, 90), (180, 270)] {
                let (_, _, _, _, na, ns) = axes(d);
                let mut n = [0.0; 3];
                n[na] = ns;
                // normal as the point 8 + 8n relative to the centre
                let p = rotate_point([8.0 + 8.0 * n[0], 8.0 + 8.0 * n[1], 8.0 + 8.0 * n[2]], x, y);
                let (_, _, _, _, ra, rs) = axes(d.rotated(x, y));
                let mut want = [8.0; 3];
                want[ra] += 8.0 * rs;
                for k in 0..3 {
                    assert!(
                        (p[k] - want[k]).abs() < 1e-4,
                        "{d:?} {x} {y}: {p:?} vs {want:?}"
                    );
                }
                let back = unrotate_point(p, x, y);
                for k in 0..3 {
                    assert!((back[k] - (8.0 + 8.0 * n[k])).abs() < 1e-4);
                }
            }
        }
    }

    #[test]
    fn a_bottom_slab_turned_by_x_90_sits_on_the_south_side() {
        let slab = cube([0.0; 3], [16.0, 2.0, 16.0]);
        let (lo, hi) = rotated_box(&slab, 90, 0);
        assert_eq!((lo, hi), ([0.0, 0.0, 14.0], [16.0, 16.0, 16.0]));
    }

    #[test]
    fn a_full_cube_shows_its_texture_from_every_side() {
        let p = vec![part(vec![cube([0.0; 3], [16.0; 3])], 0, 0)];
        let up = render_side(&p, Dir::Up, [255; 3]).unwrap();
        assert_eq!(up.size, 16);
        assert_eq!(pixel(&up, 0, 0), [255, 0, 0, 255]);
        assert_eq!(pixel(&up, 15, 0), [0, 255, 0, 255]);
        assert_eq!(pixel(&up, 0, 15), [0, 0, 255, 255]);
        assert_eq!(pixel(&up, 15, 15), [255, 255, 255, 255]);
        for d in Dir::ALL {
            let s = render_side(&p, d, [255; 3]).unwrap();
            assert!(s.rgba.iter().all(|c| c[3] == 255), "{d:?}");
        }
    }

    #[test]
    fn a_face_rotation_of_90_turns_the_texture_clockwise() {
        let mut c = cube([0.0; 3], [16.0; 3]);
        c.faces[Dir::Up as usize].as_mut().unwrap().rotation = 90;
        let s = render_side(&[part(vec![c], 0, 0)], Dir::Up, [255; 3]).unwrap();
        // the texture's top-left (red) is now at the top-right
        assert_eq!(pixel(&s, 15, 0), [255, 0, 0, 255]);
        assert_eq!(pixel(&s, 0, 0), [0, 0, 255, 255]);
    }

    #[test]
    fn a_turned_model_turns_its_top_texture_with_it() {
        let p = vec![part(vec![cube([0.0; 3], [16.0; 3])], 0, 90)];
        let s = render_side(&p, Dir::Up, [255; 3]).unwrap();
        // y 90 is clockwise seen from above: the red corner (north-west) moves to north-east
        assert_eq!(pixel(&s, 15, 0), [255, 0, 0, 255]);
        assert_eq!(pixel(&s, 15, 15), [0, 255, 0, 255]);
    }

    #[test]
    fn a_piston_arm_facing_up_shows_its_front_from_above() {
        // front face (north) is red, every other face blue; facing=up is x 270
        let blue = || ElFace {
            tex: 0,
            uv: Some([0.0, 8.0, 0.0, 8.0]),
            rotation: 0,
            tint: false,
        };
        let mut c = cube([0.0; 3], [16.0; 3]);
        for f in c.faces.iter_mut() {
            *f = Some(blue());
        }
        c.faces[Dir::North as usize].as_mut().unwrap().uv = Some([0.0, 0.0, 0.0, 0.0]);
        let up = render_side(&[part(vec![c.clone()], 270, 0)], Dir::Up, [255; 3]).unwrap();
        assert_eq!(pixel(&up, 8, 8), [255, 0, 0, 255]);
        let flat = render_side(&[part(vec![c], 0, 0)], Dir::Up, [255; 3]).unwrap();
        assert_eq!(pixel(&flat, 8, 8), [0, 0, 255, 255]);
    }

    #[test]
    fn heights_decide_what_is_seen_and_gaps_stay_empty() {
        let slab = cube([0.0; 3], [16.0, 8.0, 16.0]);
        let post = cube([4.0, 0.0, 4.0], [12.0, 14.0, 12.0]);
        let p = vec![part(vec![slab.clone(), post], 0, 0)];
        let up = render_side(&p, Dir::Up, [255; 3]).unwrap();
        assert!(up.rgba.iter().all(|c| c[3] == 255));
        // from the north the slab covers the lower half, the post sticks out above in the middle
        let n = render_side(&p, Dir::North, [255; 3]).unwrap();
        assert_eq!(pixel(&n, 0, 0)[3], 0, "top-left is empty");
        assert_eq!(pixel(&n, 8, 3)[3], 255, "post");
        assert_eq!(pixel(&n, 0, 9)[3], 255, "slab");
        assert_eq!(pixel(&n, 0, 7)[3], 0);
        // nothing from the top
        let none = render_side(&[part(vec![], 0, 0)], Dir::Up, [255; 3]);
        assert!(none.is_none());
    }

    #[test]
    fn a_rail_is_a_flat_sheet_with_transparent_texels() {
        let tex = Rc::new(TexStats {
            size: 2,
            rgba: vec![
                [90, 90, 90, 255],
                [0, 0, 0, 0],
                [0, 0, 0, 0],
                [90, 90, 90, 255],
            ],
            color: [90; 3],
            coverage: 0.5,
        });
        let rail = Element {
            from: [0.0, 1.0, 0.0],
            to: [16.0, 1.0, 16.0],
            faces: [face(0), face(0), None, None, None, None],
        };
        let p = Part {
            model: Rc::new(ModelData {
                elements: vec![rail],
                tex: vec![tex],
            }),
            x: 0,
            y: 0,
            uvlock: false,
        };
        let s = render_side(&[p], Dir::Up, [255; 3]).unwrap();
        assert_eq!(pixel(&s, 0, 0)[3], 255);
        assert_eq!(pixel(&s, 15, 0)[3], 0);
        // a flat sheet has no side
    }

    #[test]
    fn a_transparent_texel_shows_the_layer_below_and_tints_are_baked_when_mixed() {
        let overlay_tex = Rc::new(TexStats {
            size: 1,
            rgba: vec![[200, 200, 200, 255]],
            color: [200; 3],
            coverage: 1.0,
        });
        let base_tex = Rc::new(TexStats {
            size: 1,
            rgba: vec![[100, 50, 0, 255]],
            color: [100, 50, 0],
            coverage: 1.0,
        });
        let base = cube([0.0; 3], [16.0; 3]);
        let mut over = cube([0.0; 3], [16.0; 3]);
        for f in over.faces.iter_mut().flatten() {
            f.tex = 1;
            f.tint = true;
        }
        let mk = |els: Vec<Element>| Part {
            model: Rc::new(ModelData {
                elements: els,
                tex: vec![base_tex.clone(), overlay_tex.clone()],
            }),
            x: 0,
            y: 0,
            uvlock: false,
        };
        // overlay opaque and tinted, base untinted: mixed only if both contribute -> here the
        // overlay hides the base completely, so the sprite is simply tinted
        let s = render_side(
            &[mk(vec![base.clone(), over.clone()])],
            Dir::Up,
            [100, 200, 100],
        )
        .unwrap();
        assert!(s.tinted);
        assert_eq!(pixel(&s, 0, 0), [200, 200, 200, 255]);
        // a half transparent overlay lets the base through: tinted and plain together -> baked
        let half = Rc::new(TexStats {
            size: 1,
            rgba: vec![[200, 200, 200, 128]],
            color: [200; 3],
            coverage: 0.5,
        });
        let mut p = mk(vec![base, over]);
        p.model = Rc::new(ModelData {
            elements: p.model.elements.clone(),
            tex: vec![base_tex.clone(), half],
        });
        let s = render_side(&[p], Dir::Up, [100, 200, 100]).unwrap();
        assert!(!s.tinted, "baked sprites are not tinted again");
        let c = pixel(&s, 0, 0);
        assert_eq!(c[3], 255);
        assert!(c[1] > c[0], "green after the bake: {c:?}");
    }

    #[test]
    fn uvlock_keeps_the_texture_upright_in_the_world() {
        let mk = |uvlock: bool| {
            let mut p = part(vec![cube([0.0; 3], [16.0; 3])], 0, 90);
            p.uvlock = uvlock;
            render_side(&[p], Dir::Up, [255; 3]).unwrap()
        };
        assert_eq!(pixel(&mk(true), 0, 0), [255, 0, 0, 255]);
        assert_eq!(pixel(&mk(false), 0, 0), [0, 0, 255, 255]);
    }
}
