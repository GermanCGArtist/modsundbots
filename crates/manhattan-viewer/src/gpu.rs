use crate::terrain::{Face, Terrain};
use anyhow::{Context, Result};
use claudius_assets::{BlockPalette, StateDetail};
use glam::{Mat4, Vec3};
use std::{path::Path, sync::Arc};
use wgpu::*;
use winit::window::Window;
pub struct Gpu {
    pub instance: Instance,
    pub adapter: Adapter,
    pub device: Device,
    pub queue: Queue,
    pub palette: Option<BlockPalette>,
    atlas: TextureView,
    pipeline: RenderPipeline,
    format: TextureFormat,
}
fn local_palette(path: &Path) -> Option<BlockPalette> {
    let mut files: Vec<_> = path
        .read_dir()
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    files.sort_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
    files.into_iter().rev().find_map(|p| {
        let jar = p.join(format!("{}.jar", p.file_name()?.to_str()?));
        BlockPalette::from_jar_detailed(&jar, &[], StateDetail::Sides).ok()
    })
}
impl Gpu {
    pub async fn new(window: Arc<Window>, versions: &Path) -> Result<Self> {
        let instance = Instance::default();
        let surface = instance.create_surface(window)?;
        let adapter = instance
            .request_adapter(&RequestAdapterOptions {
                compatible_surface: Some(&surface),
                ..Default::default()
            })
            .await
            .context("No GPU adapter")?;
        let (device, queue) = adapter
            .request_device(&DeviceDescriptor::default(), None)
            .await?;
        let format = surface
            .get_default_config(&adapter, 1, 1)
            .context("No surface")?
            .format;
        let palette = local_palette(versions);
        let texture = device.create_texture(&TextureDescriptor {
            label: None,
            size: Extent3d {
                width: 2048,
                height: 2048,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::Rgba8UnormSrgb,
            usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
            view_formats: &[],
        });
        if let Some(p) = &palette {
            let mut pixels = vec![[0u8; 4]; 2048 * 2048];
            for (i, t) in p.textures().iter().take(16383).enumerate() {
                let slot = i + 1;
                for y in 0..16 {
                    for x in 0..16 {
                        pixels[((slot / 128) * 16 + y) * 2048 + slot % 128 * 16 + x] =
                            t.rgba[(y * t.size / 16) * t.size + x * t.size / 16];
                    }
                }
            }
            queue.write_texture(
                texture.as_image_copy(),
                bytemuck::cast_slice(&pixels),
                TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(8192),
                    rows_per_image: None,
                },
                texture.size(),
            );
        }
        let atlas = texture.create_view(&Default::default());
        let shader = device.create_shader_module(include_wgsl!("terrain.wgsl"));
        let pipeline=device.create_render_pipeline(&RenderPipelineDescriptor{
 label:None,layout:None,vertex:VertexState{module:&shader,entry_point:Some("vs"),compilation_options:Default::default(),buffers:&[VertexBufferLayout{array_stride:std::mem::size_of::<Face>() as u64,step_mode:VertexStepMode::Instance,attributes:&vertex_attr_array![0=>Float32x3,1=>Uint32,2=>Uint32,3=>Unorm8x4,4=>Float32x3]}]},
 primitive:PrimitiveState::default(),depth_stencil:Some(DepthStencilState{format:TextureFormat::Depth32Float,depth_write_enabled:true,depth_compare:CompareFunction::Less,stencil:Default::default(),bias:Default::default()}),multisample:Default::default(),
 fragment:Some(FragmentState{module:&shader,entry_point:Some("fs"),compilation_options:Default::default(),targets:&[Some(ColorTargetState{format,blend:Some(BlendState::ALPHA_BLENDING),write_mask:ColorWrites::ALL})]}),multiview:None,cache:None});
        Ok(Self {
            instance,
            adapter,
            device,
            queue,
            palette,
            atlas,
            pipeline,
            format,
        })
    }
}
pub struct SurfaceState {
    surface: Surface<'static>,
    config: SurfaceConfiguration,
    depth: TextureView,
    camera: Buffer,
    group: BindGroup,
    ui: egui::Context,
    renderer: egui_wgpu::Renderer,
}
fn depth(device: &Device, w: u32, h: u32) -> TextureView {
    device
        .create_texture(&TextureDescriptor {
            label: None,
            size: Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::Depth32Float,
            usage: TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
        .create_view(&Default::default())
}
impl SurfaceState {
    pub fn new(g: &Gpu, win: Arc<Window>) -> Result<Self> {
        let size = win.inner_size();
        let surface = g.instance.create_surface(win)?;
        let mut config = surface
            .get_default_config(&g.adapter, size.width.max(1), size.height.max(1))
            .context("Window unavailable")?;
        config.format = g.format;
        surface.configure(&g.device, &config);
        let camera = g.device.create_buffer(&BufferDescriptor {
            label: None,
            size: 64,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let group = g.device.create_bind_group(&BindGroupDescriptor {
            label: None,
            layout: &g.pipeline.get_bind_group_layout(0),
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: camera.as_entire_binding(),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: BindingResource::TextureView(&g.atlas),
                },
            ],
        });
        let depth = depth(&g.device, config.width, config.height);
        Ok(Self {
            surface,
            config,
            depth,
            camera,
            group,
            ui: Default::default(),
            renderer: egui_wgpu::Renderer::new(&g.device, g.format, None, 1, false),
        })
    }
    pub fn resize(&mut self, g: &Gpu, w: u32, h: u32) {
        if w == 0 || h == 0 {
            return;
        }
        self.config.width = w;
        self.config.height = h;
        self.surface.configure(&g.device, &self.config);
        self.depth = depth(&g.device, w, h);
    }
    pub fn draw(
        &mut self,
        g: &Gpu,
        terrain: &Terrain,
        matrix: Mat4,
        actors: &[Face],
        hud: impl Fn(&egui::Context, usize),
    ) {
        let frame = match self.surface.get_current_texture() {
            Ok(f) => f,
            Err(_) => {
                self.surface.configure(&g.device, &self.config);
                return;
            }
        };
        let view = frame.texture.create_view(&Default::default());
        g.queue.write_buffer(
            &self.camera,
            0,
            bytemuck::cast_slice(&matrix.to_cols_array()),
        );
        let mut enc = g.device.create_command_encoder(&Default::default());
        let entities = (!actors.is_empty()).then(|| crate::terrain::upload(&g.device, actors));
        let mut count = 0;
        {
            let mut pass = enc.begin_render_pass(&RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Clear(Color {
                            r: 0.31,
                            g: 0.56,
                            b: 0.86,
                            a: 1.,
                        }),
                        store: StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(RenderPassDepthStencilAttachment {
                    view: &self.depth,
                    depth_ops: Some(Operations {
                        load: LoadOp::Clear(1.),
                        store: StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
            pass.set_pipeline(&g.pipeline);
            pass.set_bind_group(0, &self.group, &[]);
            for (&(x, y, z), (buffer, n)) in &terrain.buffers {
                let c = matrix
                    * (Vec3::new(x as f32, y as f32, z as f32) * 16. + Vec3::splat(8.)).extend(1.);
                if c.w < -14.
                    || c.x.abs() > c.w + 14. * (1. + matrix.row(0).truncate().length())
                    || c.y.abs() > c.w + 14. * (1. + matrix.row(1).truncate().length())
                {
                    continue;
                }
                pass.set_vertex_buffer(0, buffer.slice(..));
                pass.draw(0..6, 0..*n);
                count += 1;
            }
            if let Some((b, n)) = &entities {
                pass.set_vertex_buffer(0, b.slice(..));
                pass.draw(0..6, 0..*n);
            }
        }
        let [w, h] = [self.config.width, self.config.height];
        let out = self.ui.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(w as f32, h as f32),
                )),
                ..Default::default()
            },
            |ctx| hud(ctx, count),
        );
        for (id, delta) in &out.textures_delta.set {
            self.renderer
                .update_texture(&g.device, &g.queue, *id, delta);
        }
        let jobs = self.ui.tessellate(out.shapes, out.pixels_per_point);
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [w, h],
            pixels_per_point: out.pixels_per_point,
        };
        let cmds = self
            .renderer
            .update_buffers(&g.device, &g.queue, &mut enc, &jobs, &screen);
        {
            let pass = enc.begin_render_pass(&RenderPassDescriptor {
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Load,
                        store: StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            self.renderer
                .render(&mut pass.forget_lifetime(), &jobs, &screen);
        }
        for id in out.textures_delta.free {
            self.renderer.free_texture(&id);
        }
        g.queue.submit(cmds.into_iter().chain([enc.finish()]));
        frame.present();
    }
}
