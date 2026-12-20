use std::io::Cursor;

use eframe::egui::{self, Color32};
use mub_core::{AppPaths, Profile, fs_util::atomic_write_bytes};

fn path(paths: &AppPaths, profile: &Profile) -> std::path::PathBuf {
    paths.instance_dir(&profile.id).join("profile-picture.png")
}

fn texture_key(paths: &AppPaths, profile: &Profile) -> egui::Id {
    egui::Id::new(("profile-picture", path(paths, profile)))
}

pub fn paint(
    ui: &mut egui::Ui,
    paths: &AppPaths,
    profile: &Profile,
    fg: Color32,
    bg: Color32,
    size: f32,
) {
    let key = texture_key(paths, profile);
    let ctx = ui.ctx();
    let texture = ctx
        .data(|d| d.get_temp::<Option<egui::TextureHandle>>(key))
        .unwrap_or_else(|| {
            let texture = image::open(path(paths, profile)).ok().map(|image| {
                let pixels = image.to_rgba8();
                let dimensions = [pixels.width() as usize, pixels.height() as usize];
                ctx.load_texture(
                    format!("profile-picture-{}", profile.id),
                    egui::ColorImage::from_rgba_unmultiplied(dimensions, pixels.as_raw()),
                    egui::TextureOptions::LINEAR,
                )
            });
            ctx.data_mut(|d| d.insert_temp(key, texture.clone()));
            texture
        });
    if let Some(texture) = texture {
        ui.add(egui::Image::new((texture.id(), egui::Vec2::splat(size))));
    } else {
        super::theme::paint_avatar_tile(ui, &profile.name, fg, bg, size);
    }
}

pub fn controls(
    ui: &mut egui::Ui,
    paths: &AppPaths,
    profile: &Profile,
) -> Option<Result<(), Box<dyn std::error::Error>>> {
    let dest = path(paths, profile);
    let result = if ui.button("Choose profile picture…").clicked() {
        let source = rfd::FileDialog::new()
            .add_filter("Images", &["png", "jpg", "jpeg", "webp"])
            .pick_file()?;
        (|| {
            let mut reader = image::ImageReader::open(source)?.with_guessed_format()?;
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(8192);
            limits.max_image_height = Some(8192);
            limits.max_alloc = Some(128 * 1024 * 1024);
            reader.limits(limits);
            let image =
                reader
                    .decode()?
                    .resize_to_fill(128, 128, image::imageops::FilterType::Lanczos3);
            let mut bytes = Cursor::new(Vec::new());
            image.write_to(&mut bytes, image::ImageFormat::Png)?;
            atomic_write_bytes(&dest, bytes.get_ref())?;
            Ok(())
        })()
    } else if dest.exists() && ui.button("Remove picture").clicked() {
        std::fs::remove_file(dest).map_err(Into::into)
    } else {
        return None;
    };
    if result.is_ok() {
        ui.ctx()
            .data_mut(|d| d.remove::<Option<egui::TextureHandle>>(texture_key(paths, profile)));
    }
    Some(result)
}
