//! Building blocks of the texture engine (backlog A1-A3). Everything here is pure (std only,
//! no block names, no JSON) so that it can be tested alone; the extraction does not use it yet.
//!
//! - A1 [`over`] / [`composite`]: alpha compositing of the layers of one block column
//!   (leaves, glass, ice) front to back.
//! - A2 [`rasterize_top`]: which texel of which model element a top-down view sees at every
//!   pixel of a block (torches, slabs, trapdoors, rails, plants).
//! - A3 [`parse_variant_key`] / [`pick_variant`] / [`Condition`]: choose the model of a block
//!   state from the `variants` and `multipart` parts of a blockstate file.

// ---------------------------------------------------------------- A1: alpha compositing

/// A colour with straight (not premultiplied) alpha: red, green, blue in 0..=255, alpha in 0..=1.
pub type Rgba = [f32; 4];

/// `front` laid over `back` (the usual "over" operator); the result is straight again.
pub fn over(front: Rgba, back: Rgba) -> Rgba {
    let a = front[3] + back[3] * (1.0 - front[3]);
    if a <= 0.0 {
        return [0.0; 4];
    }
    let mix = |f: f32, b: f32| (f * front[3] + b * back[3] * (1.0 - front[3])) / a;
    [
        mix(front[0], back[0]),
        mix(front[1], back[1]),
        mix(front[2], back[2]),
        a,
    ]
}

/// The look of a column of layers, nearest to the viewer first. Stops as soon as the result is
/// opaque, so the layers below an opaque one cost nothing.
pub fn composite(layers: impl IntoIterator<Item = Rgba>) -> Rgba {
    let mut out: Rgba = [0.0; 4];
    for layer in layers {
        // `out` is in front of `layer`
        out = over(out, layer);
        if out[3] >= 0.999 {
            break;
        }
    }
    out
}

// ---------------------------------------------------------------- A2: top-down rasterizer

/// A box of a block model, in model units (0..=16 per block side), with the uv of its top face.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cuboid {
    pub from: [f32; 3],
    pub to: [f32; 3],
    /// `[u0, v0, u1, v1]` in texture units 0..=16; `None` = the face's own x/z extent (the
    /// game's default).
    pub uv: Option<[f32; 4]>,
    /// Rotation of the texture on the face, clockwise: 0, 90, 180 or 270.
    pub rotation: u16,
}

/// What a pixel of the top-down view shows: texel position (0..=16) of element `element`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    pub element: usize,
    pub u: f32,
    pub v: f32,
}

/// Top-down view of a block on a `size` x `size` pixel grid (row = z, column = x). Each pixel
/// reports the highest element that covers its centre (on a tie the later element, as in the
/// game's draw order), with the texture position of its top face.
pub fn rasterize_top(elements: &[Cuboid], size: usize) -> Vec<Option<Hit>> {
    let mut out = vec![None; size * size];
    let step = 16.0 / size as f32;
    for z in 0..size {
        for x in 0..size {
            let (px, pz) = ((x as f32 + 0.5) * step, (z as f32 + 0.5) * step);
            let mut best: Option<(f32, Hit)> = None;
            for (i, e) in elements.iter().enumerate() {
                let (w, d) = (e.to[0] - e.from[0], e.to[2] - e.from[2]);
                if w <= 0.0 || d <= 0.0 {
                    continue;
                }
                if px < e.from[0] || px >= e.to[0] || pz < e.from[2] || pz >= e.to[2] {
                    continue;
                }
                let top = e.to[1];
                if best.is_some_and(|(y, _)| y > top) {
                    continue;
                }
                // position inside the face, 0..1
                let (s, t) = ((px - e.from[0]) / w, (pz - e.from[2]) / d);
                let (s, t) = match e.rotation % 360 {
                    90 => (t, 1.0 - s),
                    180 => (1.0 - s, 1.0 - t),
                    270 => (1.0 - t, s),
                    _ => (s, t),
                };
                let [u0, v0, u1, v1] = e.uv.unwrap_or([e.from[0], e.from[2], e.to[0], e.to[2]]);
                let hit = Hit {
                    element: i,
                    u: u0 + (u1 - u0) * s,
                    v: v0 + (v1 - v0) * t,
                };
                best = Some((top, hit));
            }
            out[z * size + x] = best.map(|b| b.1);
        }
    }
    out
}

// ---------------------------------------------------------------- A3: blockstate matching

/// `"facing=north,half=top"` -> `[("facing","north"), ("half","top")]`; `""` -> `[]`.
pub fn parse_variant_key(key: &str) -> Vec<(&str, &str)> {
    key.split(',')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.trim(), v.trim()))
        .collect()
}

fn has(props: &[(&str, &str)], k: &str, v: &str) -> bool {
    props.iter().any(|&(pk, pv)| pk == k && pv == v)
}

/// Index of the variant that fits the block state: every property named in its key must have
/// that value; of several fitting variants the one that names the most properties wins (the
/// plain `""` key is the fallback). `variants` are the keys of the file's `variants` object.
pub fn pick_variant(variants: &[&str], props: &[(&str, &str)]) -> Option<usize> {
    let mut best: Option<(usize, usize)> = None;
    for (i, key) in variants.iter().enumerate() {
        let wanted = parse_variant_key(key);
        if wanted.iter().all(|&(k, v)| has(props, k, v)) {
            let n = wanted.len();
            if best.is_none_or(|(_, bn)| n > bn) {
                best = Some((i, n));
            }
        }
    }
    best.map(|b| b.0)
}

/// The `when` of a multipart entry.
#[derive(Clone, Debug, PartialEq)]
pub enum Condition {
    /// Always applies (an entry without `when`).
    Always,
    /// All listed properties match; a value `"a|b"` accepts either, `"!a"` anything but a.
    Props(Vec<(String, String)>),
    /// `{"OR": [...]}`
    Or(Vec<Condition>),
    /// `{"AND": [...]}`
    And(Vec<Condition>),
}

/// A property value of a blockstate file as text (`"true"`, `true` and `1` all occur).
pub fn json_scalar(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

impl Condition {
    /// The `when` object of a multipart entry (`None` = no `when`).
    pub fn from_json(v: Option<&serde_json::Value>) -> Condition {
        let Some(o) = v.and_then(serde_json::Value::as_object) else {
            return Condition::Always;
        };
        let list = |a: &serde_json::Value| -> Vec<Condition> {
            a.as_array()
                .map(|a| a.iter().map(|c| Condition::from_json(Some(c))).collect())
                .unwrap_or_default()
        };
        if let Some(a) = o.get("OR") {
            return Condition::Or(list(a));
        }
        if let Some(a) = o.get("AND") {
            return Condition::And(list(a));
        }
        Condition::Props(o.iter().map(|(k, v)| (k.clone(), json_scalar(v))).collect())
    }

    pub fn eval(&self, props: &[(&str, &str)]) -> bool {
        match self {
            Condition::Always => true,
            Condition::Props(list) => list.iter().all(|(k, want)| {
                let (negate, want) = match want.strip_prefix('!') {
                    Some(rest) => (true, rest),
                    None => (false, want.as_str()),
                };
                let hit = want.split('|').any(|v| has(props, k, v));
                hit != negate
            }),
            Condition::Or(list) => list.iter().any(|c| c.eval(props)),
            Condition::And(list) => list.iter().all(|c| c.eval(props)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: Rgba = [255.0, 0.0, 0.0, 1.0];
    const BLUE: Rgba = [0.0, 0.0, 255.0, 1.0];

    #[test]
    fn opaque_front_hides_the_back() {
        assert_eq!(over(RED, BLUE), RED);
        assert_eq!(over([0.0; 4], BLUE), BLUE);
        assert_eq!(over([0.0; 4], [0.0; 4]), [0.0; 4]);
    }

    #[test]
    fn half_transparent_glass_mixes_with_what_is_behind() {
        let glass = [255.0, 0.0, 0.0, 0.5];
        let r = over(glass, BLUE);
        assert!((r[3] - 1.0).abs() < 1e-6);
        assert!((r[0] - 127.5).abs() < 1e-3 && (r[2] - 127.5).abs() < 1e-3);
    }

    #[test]
    fn layers_add_up_and_the_scan_stops_at_an_opaque_one() {
        let leaf = [0.0, 200.0, 0.0, 0.5];
        let r = composite([leaf, leaf]);
        assert!((r[3] - 0.75).abs() < 1e-6);
        assert!(
            (r[1] - 200.0).abs() < 1e-3,
            "same colour stays the same colour"
        );
        // nothing after the opaque layer is looked at
        let mut seen = 0;
        let layers = [leaf, RED, BLUE].into_iter().inspect(|_| seen += 1);
        let r = composite(layers);
        assert_eq!(seen, 2);
        assert!((r[3] - 1.0).abs() < 1e-6 && r[0] > 100.0 && r[2] == 0.0);
        assert_eq!(composite([]), [0.0; 4]);
    }

    fn cube(from: [f32; 3], to: [f32; 3]) -> Cuboid {
        Cuboid {
            from,
            to,
            uv: None,
            rotation: 0,
        }
    }

    #[test]
    fn a_full_cube_covers_every_pixel_with_identity_uv() {
        let v = rasterize_top(&[cube([0.0; 3], [16.0; 3])], 16);
        assert!(v.iter().all(Option::is_some));
        let h = v[3 * 16 + 5].unwrap();
        assert_eq!((h.element, h.u, h.v), (0, 5.5, 3.5));
    }

    #[test]
    fn a_torch_covers_two_by_two_pixels() {
        let torch = cube([7.0, 0.0, 7.0], [9.0, 10.0, 9.0]);
        let v = rasterize_top(&[torch], 16);
        let covered: Vec<usize> = (0..256).filter(|&i| v[i].is_some()).collect();
        assert_eq!(
            covered,
            vec![7 * 16 + 7, 7 * 16 + 8, 8 * 16 + 7, 8 * 16 + 8]
        );
    }

    #[test]
    fn the_higher_element_wins_and_ties_go_to_the_later_one() {
        let slab = cube([0.0; 3], [16.0, 8.0, 16.0]);
        let post = cube([4.0, 0.0, 4.0], [12.0, 14.0, 12.0]);
        let v = rasterize_top(&[post, slab], 16);
        assert_eq!(
            v[8 * 16 + 8].unwrap().element,
            0,
            "post is higher than the slab"
        );
        assert_eq!(v[0].unwrap().element, 1);
        let a = cube([0.0; 3], [16.0, 8.0, 16.0]);
        let b = cube([0.0; 3], [16.0, 8.0, 16.0]);
        assert_eq!(rasterize_top(&[a, b], 4)[0].unwrap().element, 1);
        // nothing at all
        assert!(rasterize_top(&[], 4).iter().all(Option::is_none));
    }

    #[test]
    fn explicit_uv_and_rotation_move_the_texel() {
        let mut e = cube([0.0; 3], [16.0, 1.0, 16.0]);
        e.uv = Some([0.0, 0.0, 8.0, 8.0]);
        let h = rasterize_top(&[e], 2)[0].unwrap();
        assert_eq!((h.u, h.v), (2.0, 2.0));
        // the top-right pixel of a face rotated clockwise by 90 shows the texture's top-left
        let mut r = cube([0.0; 3], [16.0, 1.0, 16.0]);
        r.rotation = 90;
        let top_right = rasterize_top(&[r], 16)[15].unwrap();
        assert!(top_right.u < 1.0 && top_right.v < 1.0, "{top_right:?}");
        // four quarter turns are the identity, a half turn flips both axes
        let at = |rot: u16| {
            let mut e = cube([0.0; 3], [16.0, 1.0, 16.0]);
            e.rotation = rot;
            rasterize_top(&[e], 16)[2 * 16 + 5].unwrap()
        };
        assert_eq!(at(0), at(360));
        let (a, b) = (at(0), at(180));
        assert!((a.u + b.u - 16.0).abs() < 1e-4 && (a.v + b.v - 16.0).abs() < 1e-4);
    }

    #[test]
    fn variant_keys_parse_and_the_most_specific_variant_wins() {
        assert_eq!(
            parse_variant_key("facing=north, half=top"),
            vec![("facing", "north"), ("half", "top")]
        );
        assert!(parse_variant_key("").is_empty());
        let keys = ["", "facing=north", "facing=north,half=top", "facing=south"];
        let state = [
            ("facing", "north"),
            ("half", "top"),
            ("waterlogged", "false"),
        ];
        assert_eq!(pick_variant(&keys, &state), Some(2));
        assert_eq!(pick_variant(&keys, &[("facing", "south")]), Some(3));
        assert_eq!(pick_variant(&keys, &[("facing", "east")]), Some(0));
        assert_eq!(pick_variant(&["facing=north"], &[("facing", "east")]), None);
        assert_eq!(pick_variant(&[], &[]), None);
    }

    #[test]
    fn multipart_conditions() {
        let fence = [("north", "true"), ("east", "false"), ("shape", "straight")];
        let p = |k: &str, v: &str| Condition::Props(vec![(k.to_string(), v.to_string())]);
        assert!(Condition::Always.eval(&fence));
        assert!(p("north", "true").eval(&fence));
        assert!(!p("east", "true").eval(&fence));
        assert!(p("shape", "straight|curved").eval(&fence));
        assert!(p("shape", "!curved").eval(&fence));
        assert!(!p("shape", "!straight").eval(&fence));
        assert!(Condition::Or(vec![p("east", "true"), p("north", "true")]).eval(&fence));
        assert!(!Condition::And(vec![p("east", "true"), p("north", "true")]).eval(&fence));
        assert!(!Condition::Or(vec![]).eval(&fence));
        assert!(Condition::And(vec![]).eval(&fence));
    }
}
