//! Reading a client jar and resource packs (split out of lib.rs).
use super::*;

pub(super) struct TexStats {
    pub(super) size: usize,
    pub(super) rgba: Vec<[u8; 4]>,
    pub(super) color: [u8; 3],
    /// Mean alpha, 0..1.
    pub(super) coverage: f32,
}

pub(super) struct Face {
    pub(super) texture: String,
    pub(super) tinted: bool,
}

pub(super) struct ModelInfo {
    pub(super) face: Option<Face>,
    /// A side face (north first, then east, south, west) of the first element that has one.
    pub(super) side: Option<Face>,
    pub(super) particle: Option<String>,
    pub(super) full_cube: bool,
}

/// A resource pack layered over the jar: a zip file or an unpacked folder.
pub(super) enum Pack {
    Zip(zip::ZipArchive<std::fs::File>),
    Dir(PathBuf),
}

impl Pack {
    pub(super) fn open(path: &Path) -> Result<Self, String> {
        if path.is_dir() {
            return Ok(Pack::Dir(path.to_owned()));
        }
        let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        zip::ZipArchive::new(file)
            .map(Pack::Zip)
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    pub(super) fn read(&mut self, name: &str) -> Option<Vec<u8>> {
        match self {
            Pack::Zip(z) => {
                let mut f = z.by_name(name).ok()?;
                let mut v = Vec::with_capacity(f.size() as usize);
                f.read_to_end(&mut v).ok()?;
                Some(v)
            }
            Pack::Dir(d) => std::fs::read(d.join(name)).ok(),
        }
    }

    /// File names (without extension) in `dir`, e.g. all blockstates of the pack.
    pub(super) fn list(&mut self, dir: &str, ext: &str) -> Vec<String> {
        match self {
            Pack::Zip(z) => z
                .file_names()
                .filter_map(|n| n.ok())
                .filter_map(|n| n.strip_prefix(dir)?.strip_suffix(ext).map(str::to_owned))
                .collect(),
            Pack::Dir(d) => std::fs::read_dir(d.join(dir))
                .map(|rd| {
                    rd.filter_map(|e| {
                        let n = e.ok()?.file_name().into_string().ok()?;
                        n.strip_suffix(ext).map(str::to_owned)
                    })
                    .collect()
                })
                .unwrap_or_default(),
        }
    }
}

pub(super) struct Jar {
    /// Later packs win over earlier ones; all win over the jar.
    pub(super) packs: Vec<Pack>,
    pub(super) zip: zip::ZipArchive<std::fs::File>,
    pub(super) json: HashMap<String, Option<Rc<Value>>>,
    pub(super) tex: HashMap<String, Option<Rc<TexStats>>>,
    pub(super) tex_list: Vec<Rc<TexStats>>,
    /// Name (without namespace, e.g. `block/stone`) of each slot in `tex_list`.
    pub(super) tex_names: Vec<String>,
    pub(super) tex_index: HashMap<String, u32>,
    pub(super) block_tex: HashMap<String, (u32, [u8; 3])>,
    pub(super) block_side: HashMap<String, (u32, bool)>,
    pub(super) rot: std::collections::HashMap<String, u8>,
    /// Models of block states (see `states.rs`), by model id without namespace.
    pub(super) models: HashMap<String, Option<Rc<crate::model::ModelData>>>,
    /// Tint and fixed colour multiplier [`derive`](Jar::derive) chose for each block.
    pub(super) tint_pair: HashMap<String, (Tint, [u8; 3])>,
}

/// How the biome colour (or a fixed multiplier) applies to a block whose face is `tinted`.
pub(super) fn block_tint(block: &str, tinted: bool) -> (Tint, [u8; 3]) {
    // Leaves the game never tints (no colour handler): their texture is used as it is.
    let untinted_leaves = ["cherry_leaves", "azalea_leaves", "pale_oak_leaves"]
        .iter()
        .any(|n| block.ends_with(n));
    if !tinted || untinted_leaves {
        return (Tint::None, [255; 3]);
    }
    if block == "mangrove_leaves" {
        (Tint::None, [0x92, 0xC6, 0x48])
    } else if block.contains("spruce_leaves") {
        (Tint::None, [0x61, 0x99, 0x61])
    } else if block.contains("birch_leaves") {
        (Tint::None, [0x80, 0xA7, 0x55])
    } else if block == "lily_pad" {
        (Tint::None, [0x20, 0x80, 0x30])
    } else if block.contains("leaves") || block.contains("vine") {
        (Tint::Foliage, [255; 3])
    } else {
        (Tint::Grass, [255; 3])
    }
}

pub(super) fn strip_ns(s: &str) -> &str {
    s.split_once(':').map_or(s, |(_, rest)| rest)
}

/// A texture reference is a string, or since 1.21.x also `{ "sprite": "...", ... }`.
pub(super) fn tex_name(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Object(o) => o.get("sprite").and_then(Value::as_str).map(str::to_owned),
        _ => None,
    }
}

impl Jar {
    pub(super) fn read(&mut self, name: &str) -> Option<Vec<u8>> {
        for p in self.packs.iter_mut().rev() {
            if let Some(b) = p.read(name) {
                return Some(b);
            }
        }
        let mut f = self.zip.by_name(name).ok()?;
        let mut v = Vec::with_capacity(f.size() as usize);
        f.read_to_end(&mut v).ok()?;
        Some(v)
    }

    pub(super) fn json(&mut self, name: &str) -> Option<Rc<Value>> {
        if let Some(v) = self.json.get(name) {
            return v.clone();
        }
        let v = self
            .read(name)
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .map(Rc::new);
        self.json.insert(name.to_owned(), v.clone());
        v
    }

    /// Register a texture for atlas use; blocks sharing a texture share the slot.
    pub(super) fn tex_slot(&mut self, name: &str, stats: Rc<TexStats>) -> u32 {
        let key = strip_ns(name).to_owned();
        if let Some(&i) = self.tex_index.get(&key) {
            return i;
        }
        let i = self.tex_list.len() as u32;
        self.tex_list.push(stats);
        self.tex_names.push(key.clone());
        self.tex_index.insert(key, i);
        i
    }

    pub(super) fn texture(&mut self, name: &str) -> Option<Rc<TexStats>> {
        let name = strip_ns(name).to_owned();
        if let Some(v) = self.tex.get(&name) {
            return v.clone();
        }
        let v = self
            .read(&format!("assets/minecraft/textures/{name}.png"))
            .and_then(|b| texture_stats(&b))
            .map(Rc::new);
        self.tex.insert(name, v.clone());
        v
    }

    /// Follow `parent` links, merge textures (child wins) and take the first `elements`.
    pub(super) fn resolve_model(&mut self, id: &str) -> ModelInfo {
        let mut textures: HashMap<String, String> = HashMap::new();
        let mut elements: Option<Vec<Value>> = None;
        let mut cur = strip_ns(id).to_owned();
        for _ in 0..16 {
            let Some(m) = self.json(&format!("assets/minecraft/models/{cur}.json")) else {
                break;
            };
            if let Some(t) = m.get("textures").and_then(Value::as_object) {
                for (k, v) in t {
                    if let Some(s) = tex_name(v) {
                        textures.entry(k.clone()).or_insert(s);
                    }
                }
            }
            if elements.is_none() {
                if let Some(e) = m.get("elements").and_then(Value::as_array) {
                    if !e.is_empty() {
                        elements = Some(e.clone());
                    }
                }
            }
            match m.get("parent").and_then(Value::as_str) {
                Some(p) => cur = strip_ns(p).to_owned(),
                None => break,
            }
        }

        let resolve = |mut t: String| -> Option<String> {
            for _ in 0..16 {
                match t.strip_prefix('#') {
                    Some(key) => t = textures.get(key)?.clone(),
                    None => return Some(t),
                }
            }
            None
        };

        let particle = textures.get("particle").cloned().and_then(resolve);
        let mut side = None;
        let mut face = None;
        let mut full_cube = false;
        if let Some(els) = &elements {
            let num3 = |e: &Value, k: &str| -> Option<[f64; 3]> {
                let a = e.get(k)?.as_array()?;
                Some([
                    a.first()?.as_f64()?,
                    a.get(1)?.as_f64()?,
                    a.get(2)?.as_f64()?,
                ])
            };
            full_cube = els
                .iter()
                .any(|e| num3(e, "from") == Some([0.0; 3]) && num3(e, "to") == Some([16.0; 3]));
            // Highest element that has an `up` face; otherwise any side face.
            let mut best: Option<(f64, &Value)> = None;
            for e in els {
                if let Some(f) = e.get("faces").and_then(|f| f.get("up")) {
                    let top = num3(e, "to").map_or(0.0, |t| t[1]);
                    if best.is_none_or(|(b, _)| top > b) {
                        best = Some((top, f));
                    }
                }
            }
            if best.is_none() {
                'outer: for e in els {
                    for side in ["north", "south", "east", "west"] {
                        if let Some(f) = e.get("faces").and_then(|f| f.get(side)) {
                            best = Some((0.0, f));
                            break 'outer;
                        }
                    }
                }
            }
            if let Some((_, f)) = best {
                if let Some(t) = f.get("texture").and_then(tex_name).and_then(resolve) {
                    face = Some(Face {
                        texture: t,
                        tinted: f.get("tintindex").is_some(),
                    });
                }
            }
            'sides: for e in els {
                for dir in ["north", "east", "south", "west"] {
                    if let Some(f) = e.get("faces").and_then(|f| f.get(dir)) {
                        if let Some(t) = f.get("texture").and_then(tex_name).and_then(resolve) {
                            side = Some(Face {
                                texture: t,
                                tinted: f.get("tintindex").is_some(),
                            });
                            break 'sides;
                        }
                    }
                }
            }
        }
        ModelInfo {
            face,
            side,
            particle,
            full_cube,
        }
    }

    /// Model id of the first variant / multipart entry of a blockstate file.
    pub(super) fn first_model(&mut self, block: &str) -> Option<String> {
        let bs = self.json(&format!("assets/minecraft/blockstates/{block}.json"))?;
        let entry: &Value = if let Some(v) = bs.get("variants").and_then(Value::as_object) {
            v.values().next()?
        } else {
            let m = bs.get("multipart").and_then(Value::as_array)?;
            m.first()?.get("apply")?
        };
        let entry = if let Some(a) = entry.as_array() {
            a.first()?
        } else {
            entry
        };
        entry
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    /// Does the blockstate offer several variants that differ only by `y` rotation? 0 = no;
    /// 1 = the four quarter turns 0, 90, 180, 270 in that order, equal weights (grass, dirt,
    /// stone, sand ...); 2 = two entries 0 and 180; 3 = anything else (weights, other order).
    pub(super) fn random_rotation(&mut self, block: &str) -> u8 {
        let Some(bs) = self.json(&format!("assets/minecraft/blockstates/{block}.json")) else {
            return 0;
        };
        let Some(v) = bs.get("variants").and_then(Value::as_object) else {
            return 0;
        };
        let Some(arr) = v.values().next().and_then(Value::as_array) else {
            return 0;
        };
        let ys: Vec<i64> = arr
            .iter()
            .map(|e| e.get("y").and_then(Value::as_i64).unwrap_or(0))
            .collect();
        let distinct: std::collections::HashSet<i64> = ys.iter().copied().collect();
        if distinct.len() < 2 {
            return 0;
        }
        let weighted = arr.iter().any(|e| e.get("weight").is_some());
        match (weighted, ys.as_slice()) {
            (false, [0, 90, 180, 270]) => 1,
            (false, [0, 180]) => 2,
            _ => 3,
        }
    }

    pub(super) fn derive(&mut self, block: &str) -> BlockInfo {
        if is_air(block) {
            return BlockInfo {
                color: [0, 0, 0],
                tint: Tint::None,
                kind: Kind::Air,
            };
        }
        if is_water(block) {
            return BlockInfo {
                color: WATER_COLOR,
                tint: Tint::None,
                kind: Kind::Water,
            };
        }
        if block == "lava" {
            // Frame 0 of the animated strip (texture_stats reads the first square only).
            if let Some(stats) = self.texture("block/lava_still") {
                let slot = self.tex_slot("block/lava_still", stats.clone());
                self.block_tex.insert(block.to_owned(), (slot, [255u8; 3]));
                return BlockInfo {
                    color: stats.color,
                    tint: Tint::None,
                    kind: Kind::Solid,
                };
            }
            return BlockInfo {
                color: LAVA_COLOR,
                tint: Tint::None,
                kind: Kind::Solid,
            };
        }
        let Some(model_id) = self.first_model(block) else {
            return fallback(block);
        };
        let model = self.resolve_model(&model_id);
        // Blocks drawn by entity renderers (chests, beds, signs) have no elements; the
        // model's particle texture is the best stand-in.
        let (tex_name, tinted) = match (&model.face, &model.particle) {
            (Some(f), _) => (f.texture.clone(), f.tinted),
            (None, Some(p)) => (p.clone(), false),
            _ => return fallback(block),
        };
        let Some(stats) = self.texture(&tex_name) else {
            return fallback(block);
        };
        let mut color = stats.color;
        let (tint, tex_mul) = block_tint(block, tinted);
        if tex_mul != [255; 3] {
            color = mul(color, tex_mul);
        }
        self.tint_pair.insert(block.to_owned(), (tint, tex_mul));
        let slot = self.tex_slot(&tex_name, stats.clone());
        self.block_tex.insert(block.to_owned(), (slot, tex_mul));
        let rot_code = self.random_rotation(block);
        if rot_code != 0 {
            self.rot.insert(block.to_owned(), rot_code);
        }
        if let Some(sf) = &model.side {
            if let Some(st) = self.texture(&sf.texture) {
                let sslot = self.tex_slot(&sf.texture, st);
                self.block_side.insert(block.to_owned(), (sslot, sf.tinted));
            }
        }
        let see_through = stats.coverage < 0.5 || (!model.full_cube && stats.coverage < 0.6);
        BlockInfo {
            color,
            tint,
            kind: if see_through {
                Kind::SeeThrough
            } else {
                Kind::Solid
            },
        }
    }
}

pub(super) fn parse_hex(s: &str) -> Option<[u8; 3]> {
    let h = s.strip_prefix('#')?;
    if h.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

/// 256x256 RGB colour map as rows of pixels.
pub(super) struct ColorMap(pub(super) Vec<[u8; 3]>);

impl ColorMap {
    pub(super) fn decode(bytes: &[u8]) -> Option<Self> {
        let mut dec = png::Decoder::new(Cursor::new(bytes));
        dec.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = dec.read_info().ok()?;
        let mut buf = vec![0u8; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).ok()?;
        if info.width != 256 || info.height != 256 {
            return None;
        }
        let ch = match info.color_type {
            png::ColorType::Rgb => 3,
            png::ColorType::Rgba => 4,
            _ => return None,
        };
        let mut px = Vec::with_capacity(256 * 256);
        for y in 0..256 {
            for x in 0..256 {
                let o = y * info.line_size + x * ch;
                px.push([buf[o], buf[o + 1], buf[o + 2]]);
            }
        }
        Some(Self(px))
    }

    /// Vanilla lookup: x from temperature, y from downfall scaled by temperature.
    pub(super) fn sample(&self, temperature: f64, downfall: f64) -> [u8; 3] {
        let t = temperature.clamp(0.0, 1.0);
        let d = downfall.clamp(0.0, 1.0) * t;
        let x = ((1.0 - t) * 255.0) as usize;
        let y = ((1.0 - d) * 255.0) as usize;
        self.0[y * 256 + x]
    }
}

impl Jar {
    /// Biome names (sorted) and colours from `data/minecraft/worldgen/biome/*.json`
    /// and the grass / foliage colour maps.
    pub(super) fn load_biomes(&mut self) -> (Vec<String>, Vec<BiomeColors>) {
        let mut names: Vec<String> = self
            .zip
            .file_names()
            .filter_map(|n| n.ok())
            .filter_map(|n| {
                n.strip_prefix("data/minecraft/worldgen/biome/")
                    .and_then(|n| n.strip_suffix(".json"))
                    .map(str::to_owned)
            })
            .collect();
        names.sort();
        let grass_map = self
            .read("assets/minecraft/textures/colormap/grass.png")
            .and_then(|b| ColorMap::decode(&b));
        let foliage_map = self
            .read("assets/minecraft/textures/colormap/foliage.png")
            .and_then(|b| ColorMap::decode(&b));
        let mut colors = Vec::with_capacity(names.len());
        for n in &names {
            let Some(j) = self.json(&format!("data/minecraft/worldgen/biome/{n}.json")) else {
                colors.push(BiomeColors::PLAINS);
                continue;
            };
            let temp = j.get("temperature").and_then(Value::as_f64).unwrap_or(0.5);
            let down = j.get("downfall").and_then(Value::as_f64).unwrap_or(0.5);
            let fx = j.get("effects");
            let hex = |k: &str| {
                fx.and_then(|e| e.get(k))
                    .and_then(Value::as_str)
                    .and_then(parse_hex)
            };
            let mut grass = hex("grass_color")
                .or_else(|| grass_map.as_ref().map(|m| m.sample(temp, down)))
                .unwrap_or(GRASS_DEFAULT);
            let foliage = hex("foliage_color")
                .or_else(|| foliage_map.as_ref().map(|m| m.sample(temp, down)))
                .unwrap_or(FOLIAGE_DEFAULT);
            let water = hex("water_color").unwrap_or(WATER_COLOR);
            match fx
                .and_then(|e| e.get("grass_color_modifier"))
                .and_then(Value::as_str)
            {
                Some("dark_forest") => {
                    let c = (grass[0] as u32) << 16 | (grass[1] as u32) << 8 | grass[2] as u32;
                    let v = ((c & 0xFE_FEFE) + 0x28_340A) >> 1;
                    grass = [(v >> 16) as u8, (v >> 8) as u8, v as u8];
                }
                Some("swamp") => grass = [0x6A, 0x70, 0x39],
                _ => {}
            }
            colors.push(BiomeColors {
                grass,
                foliage,
                water,
            });
        }
        (names, colors)
    }
}

/// Alpha-weighted average colour of the first (square) frame of a PNG.
/// Decode a PBR companion image (first square frame, any colour type) to RGBA8.
pub(super) fn decode_companion(bytes: &[u8]) -> Option<Companion> {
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
    let rows = h.min(w);
    if w == 0 || rows == 0 {
        return None;
    }
    let mut rgba = Vec::with_capacity(w * rows);
    for y in 0..rows {
        for x in 0..w {
            let o = y * info.line_size + x * ch;
            rgba.push(match ch {
                1 => [buf[o], buf[o], buf[o], 255],
                2 => [buf[o], buf[o], buf[o], buf[o + 1]],
                3 => [buf[o], buf[o + 1], buf[o + 2], 255],
                _ => [buf[o], buf[o + 1], buf[o + 2], buf[o + 3]],
            });
        }
    }
    Some(Companion { size: w, rgba })
}

pub(super) fn texture_stats(bytes: &[u8]) -> Option<TexStats> {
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
    let rows = h.min(w); // animated textures are vertical frame strips
    let stride = info.line_size;
    let (mut sa, mut sr, mut sg, mut sb) = (0u64, 0u64, 0u64, 0u64);
    let mut rgba = Vec::with_capacity(w * rows);
    for y in 0..rows {
        for x in 0..w {
            let o = y * stride + x * ch;
            let (r, g, b, a) = match ch {
                1 => (buf[o], buf[o], buf[o], 255),
                2 => (buf[o], buf[o], buf[o], buf[o + 1]),
                3 => (buf[o], buf[o + 1], buf[o + 2], 255),
                _ => (buf[o], buf[o + 1], buf[o + 2], buf[o + 3]),
            };
            rgba.push([r, g, b, a]);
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
        size: w,
        rgba,
        color: [avg(sr), avg(sg), avg(sb)],
        coverage: sa as f32 / (255.0 * (w * rows) as f32),
    })
}
