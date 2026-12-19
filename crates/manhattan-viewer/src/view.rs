use crate::{
    gpu::{Gpu, SurfaceState},
    terrain::{Face, Terrain},
};
use glam::{Mat4, Vec3};
use std::{
    collections::HashSet,
    sync::{Arc, mpsc::SyncSender},
    time::{Duration, Instant},
};
use viewer_protocol::{Block, Frame, Open, Request};
use winit::{
    event::{ElementState, MouseButton, WindowEvent},
    keyboard::KeyCode::*,
    keyboard::{KeyCode, PhysicalKey},
    window::{Fullscreen, Window},
};
pub struct View {
    pub win: Arc<Window>,
    pub options: Open,
    pub next: Instant,
    pub created: Instant,
    pub link: Option<SyncSender<Request>>,
    pub hidden: bool,
    focused: bool,
    terrain: Terrain,
    surface: SurfaceState,
    frame: Frame,
    last: Instant,
    received: Instant,
    from: Vec3,
    fps: f32,
    free: bool,
    eye: Vec3,
    angles: [f32; 2],
    hud: bool,
    keys: HashSet<KeyCode>,
    drag: bool,
    cursor: Option<(f64, f64)>,
    paused: bool,
    waiting: bool,
}
fn column(p: Vec3) -> (i32, i32) {
    (p.x.floor() as i32 >> 4, p.z.floor() as i32 >> 4)
}
fn center((x, y, z): Block) -> Vec3 {
    Vec3::new(x as f32, y as f32, z as f32) + Vec3::splat(0.5)
}
fn forward([yaw, pitch]: [f32; 2]) -> Vec3 {
    let (s, c) = yaw.to_radians().sin_cos();
    let (a, b) = pitch.to_radians().sin_cos();
    Vec3::new(-s * b, -a, c * b)
}
impl View {
    pub fn new(win: Arc<Window>, options: Open, g: &Gpu) -> anyhow::Result<Self> {
        let now = Instant::now();
        let surface = SurfaceState::new(g, win.clone())?;
        Ok(Self {
            win,
            options,
            next: now,
            created: now,
            link: None,
            hidden: false,
            focused: true,
            terrain: Default::default(),
            surface,
            frame: Default::default(),
            last: now,
            received: now,
            from: Vec3::ZERO,
            fps: 0.,
            free: false,
            eye: Vec3::ZERO,
            angles: [0.; 2],
            hud: true,
            keys: Default::default(),
            drag: false,
            cursor: None,
            paused: false,
            waiting: false,
        })
    }
    pub fn event(&mut self, g: &Gpu, e: WindowEvent) {
        match e {
            WindowEvent::Resized(s) => {
                self.hidden =
                    s.width == 0 || s.height == 0 || self.win.is_minimized() == Some(true);
                self.surface.resize(g, s.width, s.height);
            }
            WindowEvent::Occluded(b) => self.hidden = b,
            WindowEvent::Focused(b) => {
                self.focused = b;
                if !b {
                    self.keys.clear();
                    self.drag = false
                } else {
                    self.hidden = false
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(k) = event.physical_key {
                    if event.state.is_pressed() {
                        if !event.repeat {
                            match k {
                                KeyF => {
                                    self.free =
                                        !self.free && self.frame.loaded.contains(&column(self.eye))
                                }
                                Escape => self.free = false,
                                KeyH | F3 => self.hud = !self.hud,
                                F11 => {
                                    self.win.set_fullscreen(if self.win.fullscreen().is_none() {
                                        Some(Fullscreen::Borderless(None))
                                    } else {
                                        None
                                    })
                                }
                                _ => {}
                            }
                        }
                        self.keys.insert(k);
                    } else {
                        self.keys.remove(&k);
                    }
                }
            }
            WindowEvent::MouseInput {
                button: MouseButton::Left,
                state,
                ..
            } => self.drag = state == ElementState::Pressed,
            WindowEvent::CursorMoved { position, .. } => {
                if let Some((x, y)) = self.cursor {
                    if self.free && self.drag {
                        self.angles[0] += (position.x - x) as f32 * 0.18;
                        self.angles[1] =
                            (self.angles[1] + (position.y - y) as f32 * 0.18).clamp(-89., 89.);
                    }
                }
                self.cursor = Some((position.x, position.y));
            }
            _ => {}
        }
    }
    fn bot(&self) -> Vec3 {
        Vec3::from_array(self.frame.xyz.map(|x| x as f32))
    }
    fn interpolated(&self) -> Vec3 {
        self.from.lerp(
            self.bot(),
            (self.received.elapsed().as_secs_f32() * 20.).min(1.),
        )
    }
    pub fn accept(&mut self, g: &Gpu, mut frame: Frame) -> bool {
        if frame.seq == 0 {
            self.terrain = Default::default();
            self.frame = Frame::default();
            self.waiting = false;
            return true;
        }
        if frame.seq != self.frame.seq + 1 {
            return false;
        }
        let prev = self.interpolated();
        let dest = Vec3::from_array(frame.xyz.map(|x| x as f32));
        if frame.dimension != self.frame.dimension {
            self.terrain = Default::default();
            self.free = false;
        }
        self.from = if prev.distance(dest) > 4. || self.frame.seq == 0 {
            dest
        } else {
            prev
        };
        self.received = Instant::now();
        if self.free && !frame.loaded.contains(&column(self.eye)) {
            self.free = false;
        }
        self.terrain.update(&mut frame, g.palette.as_ref());
        self.frame = frame;
        self.waiting = false;
        true
    }
    pub fn pause(&mut self) {
        if !self.waiting && !self.paused {
            if let Some(tx) = &self.link {
                self.paused = tx
                    .try_send(Request {
                        center: None,
                        radius: 0,
                    })
                    .is_ok();
                self.waiting = self.paused;
            }
        }
    }
    pub fn draw(&mut self, g: &Gpu) {
        self.paused = false;
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f32().max(0.0001);
        self.last = now;
        let limit = if self.focused {
            self.options.fps
        } else {
            self.options.background
        }
        .max(1);
        self.next = now + Duration::from_secs_f64(1. / limit as f64);
        self.fps = self.fps * 0.85 + 0.15 / dt;
        if self.free {
            let axis =
                |a, b| self.keys.contains(&a) as i32 as f32 - self.keys.contains(&b) as i32 as f32;
            let f = forward(self.angles);
            let right = f.cross(Vec3::Y).normalize_or_zero();
            let motion =
                f * axis(KeyW, KeyS) + right * axis(KeyD, KeyA) + Vec3::Y * axis(Space, ShiftLeft);
            let dest = self.eye + motion.normalize_or_zero() * dt.min(0.1) * 12.;
            if self.frame.loaded.contains(&column(dest)) {
                self.eye = dest;
            }
        } else {
            self.eye = self.interpolated() + Vec3::Y * 1.62;
            self.angles = self.frame.angles;
        }
        if let Some(tx) = &self.link {
            if !self.waiting {
                self.waiting = tx
                    .try_send(Request {
                        center: self.free.then(|| column(self.eye)),
                        radius: self.options.radius,
                    })
                    .is_ok();
            }
        }
        self.terrain.pump(&g.device);
        let size = self.win.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let matrix = Mat4::perspective_rh(
            70f32.to_radians(),
            size.width as f32 / size.height as f32,
            0.05,
            512.,
        ) * Mat4::look_to_rh(
            self.eye,
            forward([self.angles[0], self.angles[1].clamp(-89.99, 89.99)]),
            Vec3::Y,
        );
        let mut actors = vec![];
        let mut actor = |pos: Vec3, scale: Vec3, color: [u8; 4]| {
            for side in 0..6 {
                actors.push(Face {
                    pos: (pos - scale * Vec3::new(0.5, 0., 0.5)).to_array(),
                    scale: scale.to_array(),
                    side,
                    color: u32::from_le_bytes(color),
                    slot: 0,
                });
            }
        };
        for (_, xyz, hostile, item) in &self.frame.entities {
            actor(
                Vec3::from_array(xyz.map(|x| x as f32)),
                if *item {
                    Vec3::splat(0.25)
                } else {
                    Vec3::new(0.6, 1.65, 0.6)
                },
                if *hostile {
                    [246, 78, 56, 255]
                } else {
                    [245, 192, 87, 255]
                },
            );
        }
        if self.free {
            actor(self.bot(), Vec3::new(0.6, 1.8, 0.6), [64, 236, 215, 255]);
        }
        let f = &self.frame;
        let bot = self.bot();
        let pending = self.terrain.pending();
        let draw_hud = |ctx: &egui::Context, count: usize| {
            use egui::{Color32 as C, Stroke, pos2};
            if !self.hud {
                return;
            }
            let p = ctx.debug_painter();
            let project = |v: Vec3| {
                let c = matrix * v.extend(1.);
                (c.w > 0.05).then(|| {
                    pos2(
                        (1. + c.x / c.w) * size.width as f32 * 0.5,
                        (1. - c.y / c.w) * size.height as f32 * 0.5,
                    )
                })
            };
            let line = |a, b, color, width: f32| {
                if let (Some(a), Some(b)) = (project(a), project(b)) {
                    p.line_segment([a, b], Stroke::new(width, color));
                }
            };
            let mut start = bot + Vec3::Y * 0.15;
            for &pt in &f.path {
                let end = center(pt) - Vec3::Y * 0.35;
                line(start, end, C::LIGHT_GREEN, 2.);
                start = end;
            }
            if let Some(target) = f.target {
                let low = center(target) - Vec3::splat(0.5);
                for (a, b, c) in [
                    (Vec3::X, Vec3::Y, Vec3::Z),
                    (Vec3::Y, Vec3::Z, Vec3::X),
                    (Vec3::Z, Vec3::X, Vec3::Y),
                ] {
                    for off in [Vec3::ZERO, b, c, b + c] {
                        line(low + off, low + off + a, C::YELLOW, 2.);
                    }
                }
            }
            for &(x, z) in &f.loaded {
                let base = Vec3::new((x * 16) as f32, bot.y.floor() + 0.04, (z * 16) as f32);
                for dir in [Vec3::X, Vec3::Z] {
                    line(base, base + dir * 16., C::from_white_alpha(85), 1.);
                }
            }
            let mode = if f.seq == 0 {
                "Connecting…"
            } else if self.free {
                "Free camera"
            } else {
                "First person"
            };
            let text = format!(
                "{}  ·  {}  ·  {}\nHealth {:.1}   Food {}   XYZ {:.1}  {:.1}  {:.1}\n{:.0} FPS   {:.1} ms   {} sections   {} queued   {} ms old\nF camera   Drag to look   WASD   Space / Shift   H HUD   F11 fullscreen",
                self.options.name,
                mode,
                f.activity,
                f.health,
                f.food,
                bot.x,
                bot.y,
                bot.z,
                self.fps,
                dt * 1000.,
                count,
                pending,
                self.received.elapsed().as_millis()
            );
            let galley = p.layout_no_wrap(text, egui::FontId::monospace(14.), C::WHITE);
            let at = pos2(22., 20.);
            p.rect_filled(
                egui::Rect::from_min_size(at, galley.size()).expand(10.),
                6.,
                C::from_black_alpha(185),
            );
            p.galley(at, galley, C::WHITE);
        };
        self.surface
            .draw(g, &self.terrain, matrix, &actors, draw_hud);
    }
}
