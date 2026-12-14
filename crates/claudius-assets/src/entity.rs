//! Blocks the game draws with an entity renderer instead of a block model: chests, shulker boxes.
//! Their blockstate model has no geometry (only a particle texture), so the boxes of the entity
//! model and the places of their faces in the entity texture are written down here.
//!
//! The boxes follow the game's model definitions (`ChestModel`, `ShulkerModel`); the faces of a
//! box sit in the texture like a Minecraft "cube" UV layout: top and bottom above, then the four
//! sides left to right.

use super::*;
use crate::model::{Dir, ElFace, Element, ModelData, Part};

/// Properties that decide the look of an entity block, with all their values.
pub(super) fn entity_props(block: &str) -> Option<Vec<(String, Vec<String>)>> {
    let sides = || vec!["east", "north", "south", "west"];
    let list =
        |name: &str, v: Vec<&str>| (name.to_owned(), v.into_iter().map(str::to_owned).collect());
    if chest_texture(block).is_some() {
        return Some(if block.ends_with("ender_chest") {
            vec![list("facing", sides())]
        } else {
            vec![
                list("facing", sides()),
                list("type", vec!["left", "right", "single"]),
            ]
        });
    }
    if block.ends_with("shulker_box") {
        return Some(vec![list(
            "facing",
            vec!["down", "east", "north", "south", "up", "west"],
        )]);
    }
    None
}

/// Entity texture (without `.png`, below `textures/entity/`) of a chest block, and whether it has
/// `_left` / `_right` variants for double chests.
fn chest_texture(block: &str) -> Option<(&'static str, bool)> {
    let block = block.strip_prefix("waxed_").unwrap_or(block);
    Some(match block {
        "chest" => ("chest/normal", true),
        "trapped_chest" => ("chest/trapped", true),
        "ender_chest" => ("chest/ender", false),
        "copper_chest" => ("chest/copper", true),
        "exposed_copper_chest" => ("chest/copper_exposed", true),
        "weathered_copper_chest" => ("chest/copper_weathered", true),
        "oxidized_copper_chest" => ("chest/copper_oxidized", true),
        _ => return None,
    })
}

/// A box of an entity model: block-space corners, the texture offset of its UV layout and its
/// dimensions in texels.
struct Cube {
    from: [f32; 3],
    to: [f32; 3],
    tex_offs: [f32; 2],
    dims: [f32; 3],
}

/// The faces of a cube in the texture, as an [`Element`] using texture 0. `tex_px` is the
/// texture's width in texels (uv units are 0..16 over the whole texture).
/// With `top_right` the top of the box sits right of its bottom in the texture (chests); the
/// shulker textures have the usual layout, the top left of the bottom.
fn cube(c: &Cube, tex_px: f32, top_right: bool) -> Element {
    let [u, v] = c.tex_offs;
    let [w, h, d] = c.dims;
    let k = 16.0 / tex_px;
    let uv = |u0: f32, v0: f32, u1: f32, v1: f32| Some([u0 * k, v0 * k, u1 * k, v1 * k]);
    let face = |uv: Option<[f32; 4]>| {
        Some(ElFace {
            tex: 0,
            uv,
            rotation: 0,
            tint: false,
        })
    };
    let mut faces: [Option<ElFace>; 6] = Default::default();
    // the lid of a chest is the light planks at x 28, the dark inside of the lid is at x 14
    let (up_u, down_u) = if top_right {
        (u + d + w, u + d)
    } else {
        (u + d, u + d + w)
    };
    faces[Dir::Up as usize] = face(uv(up_u, v, up_u + w, v + d));
    faces[Dir::Down as usize] = face(uv(down_u, v, down_u + w, v + d));
    faces[Dir::North as usize] = face(uv(u + d, v + d, u + d + w, v + d + h));
    faces[Dir::East as usize] = face(uv(u + d + w, v + d, u + 2.0 * d + w, v + d + h));
    faces[Dir::South as usize] = face(uv(u + 2.0 * d + w, v + d, u + 2.0 * d + 2.0 * w, v + d + h));
    faces[Dir::West as usize] = face(uv(u, v + d, u + d, v + d + h));
    Element {
        from: c.from,
        to: c.to,
        faces,
    }
}

/// The top of each half of a double chest has a dark rim on the seam side in the texture: leave
/// that texel out, so that the two halves meet instead of showing a dark line.
fn trim_seam(lid: &mut Element, kind: &str, tex_px: f32) {
    let k = 16.0 / tex_px;
    if let Some(uv) = lid.faces[Dir::Up as usize]
        .as_mut()
        .and_then(|f| f.uv.as_mut())
    {
        match kind {
            "left" => uv[2] -= k,
            "right" => uv[0] += k,
            _ => {}
        }
    }
}

impl Jar {
    /// A whole entity texture as a square texture (a wide one is padded with transparent rows).
    fn entity_texture(&mut self, name: &str) -> Option<Rc<TexStats>> {
        let key = format!("entity/{name}");
        if let Some(t) = self.tex.get(&key) {
            return t.clone();
        }
        let bytes = self.read(&format!("assets/minecraft/textures/entity/{name}.png"));
        let stats = bytes.and_then(|b| full_texture(&b)).map(Rc::new);
        self.tex.insert(key, stats.clone());
        stats
    }

    /// The model parts of an entity block in the given state (front of the model = north).
    pub(super) fn entity_parts(&mut self, block: &str, props: &[(&str, &str)]) -> Vec<Part> {
        let get = |k: &str| props.iter().find(|(p, _)| *p == k).map(|(_, v)| *v);
        if let Some((tex, has_double)) = chest_texture(block) {
            let kind = match (has_double, get("type")) {
                (true, Some("left")) => "left",
                (true, Some("right")) => "right",
                _ => "single",
            };
            let name = match kind {
                "left" => format!("{tex}_left"),
                "right" => format!("{tex}_right"),
                _ => tex.to_owned(),
            };
            let Some(texture) = self.entity_texture(&name) else {
                return Vec::new();
            };
            let px = texture.size as f32;
            // seen from the front the left half has its seam on its right, which is the east side
            // of a chest that faces north (the model's x = 16)
            let (x0, x1) = match kind {
                "left" => (1.0, 16.0),
                "right" => (0.0, 15.0),
                _ => (1.0, 15.0),
            };
            let w = x1 - x0;
            let mut els = vec![
                cube(
                    &Cube {
                        from: [x0, 0.0, 1.0],
                        to: [x1, 10.0, 15.0],
                        tex_offs: [0.0, 19.0],
                        dims: [w, 10.0, 14.0],
                    },
                    px,
                    true,
                ),
                cube(
                    &Cube {
                        from: [x0, 9.0, 1.0],
                        to: [x1, 14.0, 15.0],
                        tex_offs: [0.0, 0.0],
                        dims: [w, 5.0, 14.0],
                    },
                    px,
                    true,
                ),
            ];
            trim_seam(&mut els[1], kind, px);
            // the latch on the front of the lid (at the seam of a double chest)
            let (lx0, lx1) = match kind {
                "left" => (15.0, 16.0),
                "right" => (0.0, 1.0),
                _ => (7.0, 9.0),
            };
            els.push(cube(
                &Cube {
                    from: [lx0, 7.0, 0.0],
                    to: [lx1, 11.0, 1.0],
                    tex_offs: [0.0, 0.0],
                    dims: [lx1 - lx0, 4.0, 1.0],
                },
                px,
                true,
            ));
            let y = match get("facing") {
                Some("east") => 90,
                Some("south") => 180,
                Some("west") => 270,
                _ => 0,
            };
            return vec![Part {
                model: Rc::new(ModelData {
                    elements: els,
                    tex: vec![texture],
                }),
                x: 0,
                y,
                uvlock: false,
            }];
        }
        if block.ends_with("shulker_box") {
            let color = block.strip_suffix("_shulker_box");
            let name = match color {
                Some(c) => format!("shulker/shulker_{c}"),
                None => "shulker/shulker".to_owned(),
            };
            let Some(texture) = self.entity_texture(&name) else {
                return Vec::new();
            };
            let px = texture.size as f32;
            let els = vec![
                cube(
                    &Cube {
                        from: [0.0, 0.0, 0.0],
                        to: [16.0, 8.0, 16.0],
                        tex_offs: [0.0, 28.0],
                        dims: [16.0, 8.0, 16.0],
                    },
                    px,
                    false,
                ),
                cube(
                    &Cube {
                        from: [0.0, 4.0, 0.0],
                        to: [16.0, 16.0, 16.0],
                        tex_offs: [0.0, 0.0],
                        dims: [16.0, 12.0, 16.0],
                    },
                    px,
                    false,
                ),
            ];
            // the model opens upwards; turn it to the facing (x then y, see `Dir::rotated`)
            let (x, y) = match get("facing") {
                Some("down") => (180, 0),
                Some("north") => (90, 0),
                Some("east") => (90, 90),
                Some("south") => (90, 180),
                Some("west") => (90, 270),
                _ => (0, 0),
            };
            return vec![Part {
                model: Rc::new(ModelData {
                    elements: els,
                    tex: vec![texture],
                }),
                x,
                y,
                uvlock: false,
            }];
        }
        Vec::new()
    }
}

/// Decode a whole PNG into a square texture; `None` when it is fully transparent or damaged.
fn full_texture(bytes: &[u8]) -> Option<TexStats> {
    let mut dec = png::Decoder::new(Cursor::new(bytes));
    dec.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let ch = match info.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Indexed => 3,
    };
    let (w, h) = (info.width as usize, info.height as usize);
    let size = w.max(h);
    let mut rgba = vec![[0u8; 4]; size * size];
    let (mut sa, mut sr, mut sg, mut sb) = (0u64, 0u64, 0u64, 0u64);
    for y in 0..h {
        for x in 0..w {
            let o = y * info.line_size + x * ch;
            let (r, g, b, a) = match ch {
                1 => (buf[o], buf[o], buf[o], 255),
                2 => (buf[o], buf[o], buf[o], buf[o + 1]),
                3 => (buf[o], buf[o + 1], buf[o + 2], 255),
                _ => (buf[o], buf[o + 1], buf[o + 2], buf[o + 3]),
            };
            rgba[y * size + x] = [r, g, b, a];
            sa += a as u64;
            sr += r as u64 * a as u64;
            sg += g as u64 * a as u64;
            sb += b as u64 * a as u64;
        }
    }
    if sa == 0 {
        return None;
    }
    let avg = |s: u64| ((s as f64 / sa as f64) + 0.5) as u8;
    Some(TexStats {
        size,
        rgba,
        color: [avg(sr), avg(sg), avg(sb)],
        coverage: sa as f32 / (255.0 * (size * size) as f32),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_faces_of_a_cube_sit_where_the_box_layout_puts_them() {
        let c = cube(
            &Cube {
                from: [1.0, 0.0, 1.0],
                to: [15.0, 5.0, 15.0],
                tex_offs: [0.0, 0.0],
                dims: [14.0, 5.0, 14.0],
            },
            64.0,
            true,
        );
        // the top of a 14 x 5 x 14 lid is at (28, 0) .. (42, 14) (the light planks of the chest
        // texture), its bottom at (14, 0), the front at (14, 14) .. (28, 19)
        assert_eq!(
            c.faces[Dir::Up as usize].as_ref().unwrap().uv,
            Some([7.0, 0.0, 10.5, 3.5])
        );
        assert_eq!(
            c.faces[Dir::Down as usize].as_ref().unwrap().uv,
            Some([3.5, 0.0, 7.0, 3.5])
        );
        assert_eq!(
            c.faces[Dir::North as usize].as_ref().unwrap().uv,
            Some([3.5, 3.5, 7.0, 4.75])
        );
    }

    #[test]
    fn the_seam_rim_of_a_double_chest_top_is_left_out() {
        let lid = |kind: &str| {
            let mut c = cube(
                &Cube {
                    from: [1.0, 9.0, 1.0],
                    to: [16.0, 14.0, 15.0],
                    tex_offs: [0.0, 0.0],
                    dims: [15.0, 5.0, 14.0],
                },
                64.0,
                true,
            );
            trim_seam(&mut c, kind, 64.0);
            c.faces[Dir::Up as usize].as_ref().unwrap().uv.unwrap()
        };
        // the top is at x 29 .. 44; a left half loses the last column, a right half the first
        assert_eq!(lid("left"), [7.25, 0.0, 10.75, 3.5]);
        assert_eq!(lid("right"), [7.5, 0.0, 11.0, 3.5]);
        assert_eq!(lid("single"), [7.25, 0.0, 11.0, 3.5]);
    }

    #[test]
    fn only_chests_and_shulker_boxes_are_entity_blocks() {
        assert!(entity_props("chest").is_some());
        assert!(entity_props("waxed_oxidized_copper_chest").is_some());
        assert!(entity_props("pink_shulker_box").is_some());
        assert!(entity_props("shulker_box").is_some());
        assert!(entity_props("stone").is_none());
        let ender = entity_props("ender_chest").unwrap();
        assert_eq!(ender.len(), 1, "an ender chest has no double form");
        assert_eq!(entity_props("chest").unwrap().len(), 2);
    }
}
