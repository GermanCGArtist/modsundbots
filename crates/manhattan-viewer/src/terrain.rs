use claudius_assets::{BlockPalette, Dir};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, mpsc},
};
use viewer_protocol::{Block, Frame};
use wgpu::util::DeviceExt;
const DELTAS: [Block; 6] = [
    (0, -1, 0),
    (0, 1, 0),
    (0, 0, -1),
    (0, 0, 1),
    (-1, 0, 0),
    (1, 0, 0),
];
fn offset(a: Block, b: Block) -> Block {
    (a.0 + b.0, a.1 + b.1, a.2 + b.2)
}
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Face {
    pub pos: [f32; 3],
    pub side: u32,
    pub slot: u32,
    pub color: u32,
    pub scale: [f32; 3],
}
#[derive(Clone, Copy, Default)]
struct Material {
    tiles: [u32; 6],
    rgba: u32,
    transparent: bool,
}
fn material(name: &str, pal: Option<&BlockPalette>) -> Material {
    let name = name.trim_start_matches("minecraft:");
    if matches!(name, "air" | "void_air" | "cave_air") {
        return Material::default();
    }
    let mut tiles = [0; 6];
    if let Some(p) = pal {
        for (i, d) in [
            Dir::Down,
            Dir::Up,
            Dir::North,
            Dir::South,
            Dir::West,
            Dir::East,
        ]
        .into_iter()
        .enumerate()
        {
            if let Some(face) = p.face_look(name, d) {
                if face.slot < 16383 {
                    tiles[i] = face.slot + 1;
                }
            }
        }
    }
    let rgb = if name.contains("water") {
        [55, 129, 211]
    } else if name.contains("leaves") || name.contains("grass") {
        [111, 170, 75]
    } else if tiles[1] > 0 {
        [255; 3]
    } else if name.contains("sand") {
        [218, 204, 154]
    } else if name.contains("snow") {
        [234, 242, 250]
    } else if name.contains("dirt") || name.contains("log") || name.contains("planks") {
        [148, 103, 71]
    } else if name.contains("lava") {
        [255, 92, 12]
    } else {
        [138, 139, 145]
    };
    let alpha = if name.contains("water") || name.contains("glass") {
        155
    } else {
        255
    };
    Material {
        tiles,
        rgba: u32::from_le_bytes([rgb[0], rgb[1], rgb[2], alpha]),
        transparent: alpha < 255 || name.contains("leaves"),
    }
}
type Data = Arc<Vec<u32>>;
type Materials = HashMap<u32, Material>;
fn mesh(
    key: Block,
    center: &[u32],
    neighbors: &[Option<Data>; 6],
    materials: &Materials,
) -> Vec<Face> {
    let mut out = Vec::new();
    for i in 0..4096 {
        let id = center[i % center.len()];
        if id == 0 {
            continue;
        }
        let Some(m) = materials.get(&id) else {
            continue;
        };
        if m.rgba == 0 {
            continue;
        }
        let (x, y, z) = ((i & 15) as i32, (i >> 8) as i32, ((i >> 4) & 15) as i32);
        for (side, &d) in DELTAS.iter().enumerate() {
            let (a, b, c) = offset((x, y, z), d);
            let cells = if (a | b | c) & !15 == 0 {
                center
            } else {
                neighbors[side]
                    .as_ref()
                    .map(|n| n.as_slice())
                    .unwrap_or(&[0])
            };
            let other =
                cells[(((b & 15) << 8) | ((c & 15) << 4) | (a & 15)) as usize % cells.len()];
            if other == id
                || materials
                    .get(&other)
                    .is_some_and(|o| o.rgba != 0 && !o.transparent)
            {
                continue;
            }
            out.push(Face {
                pos: [
                    (key.0 * 16 + x) as f32,
                    (key.1 * 16 + y) as f32,
                    (key.2 * 16 + z) as f32,
                ],
                side: side as u32,
                slot: m.tiles[side],
                color: m.rgba,
                scale: [1.; 3],
            });
        }
    }
    out
}
pub struct Terrain {
    cells: HashMap<Block, Data>,
    materials: Arc<Materials>,
    dirty: HashSet<Block>,
    busy: HashSet<Block>,
    pub buffers: HashMap<Block, (wgpu::Buffer, u32)>,
    tx: mpsc::Sender<(Block, Vec<Face>)>,
    rx: mpsc::Receiver<(Block, Vec<Face>)>,
}
impl Default for Terrain {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            cells: Default::default(),
            materials: Default::default(),
            dirty: Default::default(),
            busy: Default::default(),
            buffers: Default::default(),
            tx,
            rx,
        }
    }
}
impl Terrain {
    fn invalidate(&mut self, k: Block) {
        self.dirty.insert(k);
        for d in DELTAS {
            let n = offset(k, d);
            if self.cells.contains_key(&n) {
                self.dirty.insert(n);
            }
        }
    }
    pub fn update(&mut self, f: &mut Frame, palette: Option<&BlockPalette>) {
        if !f.palette.is_empty() {
            let map = Arc::make_mut(&mut self.materials);
            for (id, name) in f.palette.drain(..) {
                map.insert(id, material(&name, palette));
            }
        }
        if !f.removed.is_empty() {
            let removed: HashSet<_> = f.removed.drain(..).collect();
            let keys: Vec<_> = self
                .cells
                .keys()
                .copied()
                .filter(|k| removed.contains(&(k.0, k.2)))
                .collect();
            for k in keys {
                self.cells.remove(&k);
                self.buffers.remove(&k);
                self.invalidate(k);
            }
        }
        for (k, data) in f.sections.drain(..) {
            if data.len() != 4096 && data.len() != 1 {
                continue;
            }
            if data == [0] {
                self.cells.remove(&k);
                self.buffers.remove(&k);
            } else {
                self.cells.insert(k, Arc::new(data));
            }
            self.invalidate(k);
        }
    }
    pub fn pending(&self) -> usize {
        self.dirty.len() + self.busy.len()
    }
    pub fn pump(&mut self, device: &wgpu::Device) {
        for (k, faces) in self.rx.try_iter() {
            self.busy.remove(&k);
            if self.dirty.contains(&k) || !self.cells.contains_key(&k) {
                continue;
            }
            if faces.is_empty() {
                self.buffers.remove(&k);
            } else {
                self.buffers.insert(k, upload(device, &faces));
            }
        }
        let keys: Vec<_> = self
            .dirty
            .difference(&self.busy)
            .copied()
            .take(24 - self.busy.len())
            .collect();
        for k in keys {
            self.dirty.remove(&k);
            let Some(data) = self.cells.get(&k).cloned() else {
                continue;
            };
            let neighbors = DELTAS.map(|d| self.cells.get(&offset(k, d)).cloned());
            let map = self.materials.clone();
            let tx = self.tx.clone();
            self.busy.insert(k);
            rayon::spawn(move || {
                let _ = tx.send((k, mesh(k, &data, &neighbors, &map)));
            });
        }
    }
}
pub fn upload(device: &wgpu::Device, faces: &[Face]) -> (wgpu::Buffer, u32) {
    (
        device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("visible faces"),
            contents: bytemuck::cast_slice(faces),
            usage: wgpu::BufferUsages::VERTEX,
        }),
        faces.len() as u32,
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn solid_neighbors_hide_seams() {
        let map = HashMap::from([(1, material("stone", None))]);
        let mut n = std::array::from_fn(|_| None);
        assert_eq!(mesh((-1, 0, 0), &[1], &n, &map).len(), 1536);
        n[5] = Some(Arc::new(vec![1]));
        assert_eq!(mesh((-1, 0, 0), &[1], &n, &map).len(), 1280);
    }
}
