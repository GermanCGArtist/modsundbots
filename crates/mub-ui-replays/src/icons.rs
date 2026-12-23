use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

use eframe::egui::{self, Color32, ColorImage, TextureHandle, TextureOptions};
use mub_replay::extract_clip_icon;

struct LoadedIcon {
    size: [usize; 2],
    pixels: Vec<Color32>,
}

/// Bounded 4-worker icon decoder so large replay sessions never spawn unbounded OS threads.
pub struct IconLoader {
    job_tx: Option<Sender<(PathBuf, egui::Context)>>,
    pending: Arc<Mutex<HashSet<PathBuf>>>,
    loaded: Arc<Mutex<HashMap<PathBuf, Option<LoadedIcon>>>>,
}

impl Default for IconLoader {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for IconLoader {
    fn drop(&mut self) {
        self.job_tx.take();
    }
}

impl IconLoader {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel::<(PathBuf, egui::Context)>();
        let rx = Arc::new(Mutex::new(rx));
        let pending = Arc::new(Mutex::new(HashSet::new()));
        let loaded = Arc::new(Mutex::new(HashMap::new()));

        for idx in 0..4 {
            let rx_w = Arc::clone(&rx);
            let pend_w = Arc::clone(&pending);
            let load_w = Arc::clone(&loaded);
            let _ = std::thread::Builder::new()
                .name(format!("mub-replay-icon-{idx}"))
                .spawn(move || {
                    loop {
                        let job = {
                            let Ok(guard) = rx_w.lock() else {
                                break;
                            };
                            guard.recv().ok()
                        };
                        let Some((p, ctx)) = job else {
                            break;
                        };
                        let decoded = extract_clip_icon(&p).and_then(|bytes| {
                            let img = image::load_from_memory(&bytes).ok()?.to_rgba8();
                            let (w, h) = img.dimensions();
                            let pixels = img
                                .pixels()
                                .map(|px| {
                                    Color32::from_rgba_unmultiplied(px[0], px[1], px[2], px[3])
                                })
                                .collect();
                            Some(LoadedIcon {
                                size: [w as usize, h as usize],
                                pixels,
                            })
                        });
                        if let Ok(mut map) = load_w.lock() {
                            map.insert(p.clone(), decoded);
                        }
                        if let Ok(mut pend) = pend_w.lock() {
                            pend.remove(&p);
                        }
                        ctx.request_repaint();
                    }
                });
        }

        Self {
            job_tx: Some(tx),
            pending,
            loaded,
        }
    }

    pub fn request(&self, path: &Path, ctx: &egui::Context) {
        let p = path.to_path_buf();
        if let Ok(loaded) = self.loaded.lock()
            && loaded.contains_key(&p)
        {
            return;
        }
        if let Ok(mut pend) = self.pending.lock() {
            if !pend.insert(p.clone()) {
                return;
            }
        } else {
            return;
        }
        if let Some(tx) = &self.job_tx
            && tx.send((p.clone(), ctx.clone())).is_err()
            && let Ok(mut pend) = self.pending.lock()
        {
            pend.remove(&p);
        }
    }

    pub fn drain_into(
        &self,
        ctx: &egui::Context,
        cache: &mut HashMap<PathBuf, Option<TextureHandle>>,
    ) {
        let items: Vec<(PathBuf, Option<LoadedIcon>)> = if let Ok(mut map) = self.loaded.lock() {
            map.drain().collect()
        } else {
            return;
        };
        for (path, icon) in items {
            let tex = icon.map(|ic| {
                let tex_opts = if ic.size[0] <= 64 && ic.size[1] <= 64 {
                    TextureOptions::NEAREST
                } else {
                    TextureOptions::LINEAR
                };
                let img = ColorImage {
                    size: ic.size,
                    pixels: ic.pixels,
                };
                ctx.load_texture(format!("replay_icon_{}", path.display()), img, tex_opts)
            });
            cache.insert(path, tex);
        }
    }
}
