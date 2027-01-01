use super::export::*;
use super::Renderer;
use claudius_assets::BlockPalette;
use claudius_store::ingest_world_dir;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

const RED: [u8; 3] = [200, 40, 40];
const GREEN: [u8; 3] = [40, 200, 40];

fn jar(path: &Path) {
    let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let o = zip::write::SimpleFileOptions::default();
    let mut add = |name: String, bytes: &[u8]| {
        z.start_file(name, o).unwrap();
        z.write_all(bytes).unwrap();
    };
    for (block, c) in [("red", RED), ("green", GREEN)] {
        let mut png = Vec::new();
        let mut enc = png::Encoder::new(&mut png, 16, 16);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()
            .unwrap()
            .write_image_data(&c.repeat(256))
            .unwrap();
        add(format!("assets/minecraft/textures/block/{block}.png"), &png);
        add(
            format!("assets/minecraft/models/block/{block}.json"),
            format!(
                r##"{{"textures":{{"t":"block/{block}","particle":"#t"}},"elements":[{{"from":[0,0,0],"to":[16,16,16],
                "faces":{{"up":{{"texture":"#t"}},"down":{{"texture":"#t"}}}}}}]}}"##
            )
            .as_bytes(),
        );
        add(
            format!("assets/minecraft/blockstates/{block}.json"),
            format!(r#"{{"variants":{{"":{{"model":"block/{block}"}}}}}}"#).as_bytes(),
        );
    }
}

/// A chunk whose section 0 is one block.
fn chunk(x: i32, block: &str) -> Vec<u8> {
    fn name(b: &mut Vec<u8>, tag: u8, k: &str) {
        b.push(tag);
        b.extend((k.len() as u16).to_be_bytes());
        b.extend(k.as_bytes());
    }
    fn text(b: &mut Vec<u8>, v: &str) {
        b.extend((v.len() as u16).to_be_bytes());
        b.extend(v.as_bytes());
    }
    fn list(b: &mut Vec<u8>, k: &str, of: u8) {
        name(b, 9, k);
        b.push(of);
        b.extend(1i32.to_be_bytes());
    }
    let mut b = Vec::new();
    name(&mut b, 10, "");
    for (k, v) in [
        ("DataVersion", 3465),
        ("xPos", x),
        ("zPos", 0),
        ("yPos", -4),
    ] {
        name(&mut b, 3, k);
        b.extend(v.to_be_bytes());
    }
    name(&mut b, 8, "Status");
    text(&mut b, "minecraft:full");
    list(&mut b, "sections", 10);
    name(&mut b, 1, "Y");
    b.push(0);
    name(&mut b, 10, "block_states");
    list(&mut b, "palette", 10);
    name(&mut b, 8, "Name");
    text(&mut b, block);
    b.extend([0, 0]);
    name(&mut b, 10, "biomes");
    list(&mut b, "palette", 8);
    text(&mut b, "minecraft:plains");
    b.extend([0, 0, 0]);
    b
}

/// Region 0,0 with one chunk per block name, in a row from chunk 0.
fn world(dir: &Path, blocks: &[&str]) {
    let mut mca = vec![0u8; 8192];
    for (i, block) in blocks.iter().enumerate() {
        let nbt = chunk(i as i32, block);
        let sector = mca.len() / 4096;
        let mut record = ((nbt.len() + 1) as u32).to_be_bytes().to_vec();
        record.push(3); // uncompressed
        record.extend(nbt);
        record.resize(record.len().div_ceil(4096) * 4096, 0);
        mca[i * 4 + 2] = sector as u8;
        mca[i * 4 + 3] = (record.len() / 4096) as u8;
        mca.extend(record);
    }
    let region = dir.join("region");
    std::fs::create_dir_all(&region).unwrap();
    std::fs::write(region.join("r.0.0.mca"), mca).unwrap();
}

struct Fixture {
    root: PathBuf,
    r: Renderer,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Days 1 and 2 are alike (chunk 0 red), on day 3 chunk 1 is green too.
fn fixture(tag: &str) -> Fixture {
    let root = std::env::temp_dir().join(format!("claudius-export-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let store = root.join("store");
    for (day, blocks) in [
        (1, &["minecraft:red"][..]),
        (2, &["minecraft:red"][..]),
        (3, &["minecraft:red", "minecraft:green"][..]),
    ] {
        let dir = root.join(format!("Day_{day}"));
        world(&dir, blocks);
        ingest_world_dir(&store, &dir, &format!("Day_{day}")).unwrap();
    }
    jar(&root.join("client.jar"));
    let palette = BlockPalette::from_jar(&root.join("client.jar")).unwrap();
    let r = Renderer::new(store, palette).unwrap();
    Fixture { root, r }
}

fn job(f: &Fixture) -> ExportJob {
    ExportJob {
        area: Area::new(0, 0, 31, 15),
        size: 320,
        framing: Framing::Shape,
        style: Style::Textured,
        dim: "minecraft:overworld".into(),
        lo: -64,
        hi: 319,
        days: Days::default(),
        out: f.root.join("out"),
        video: None,
        images: None,
        web: false,
    }
}

/// Which of the three colours a pixel is nearest to (blocks are shaded).
fn colour(rgb: &[u8], width: u32, x: u32, y: u32) -> char {
    let p = &rgb[((y * width + x) * 3) as usize..][..3];
    if p[0] > 60 && p[0] > p[1] * 2 {
        'r'
    } else if p[1] > 60 && p[1] > p[0] * 2 {
        'g'
    } else {
        '.'
    }
}

#[test]
fn layouts_keep_shape_or_fill_16_to_9() {
    let area = Area::new(99, 49, 0, 0);
    let shape = layout(area, 3840, Framing::Shape, Style::Textured);
    assert_eq!((shape.width, shape.height, shape.level), (3840, 1920, 4));
    let wide = layout(area, 15360, Framing::Wide, Style::MapColours);
    assert_eq!((wide.width, wide.height, wide.level), (15360, 8640, 0));
    assert_eq!((wide.w, wide.x), (100.0, 0.0));
    assert_eq!((wide.h, wide.z), (56.25, -3.125));
    let tall = layout(
        Area::new(0, 0, 9, 99),
        7680,
        Framing::Shape,
        Style::Textured,
    );
    assert_eq!((tall.width, tall.height), (768, 7680));
    let far = layout(
        Area::new(0, 0, 9999, 9999),
        3840,
        Framing::Shape,
        Style::Textured,
    );
    assert_eq!(far.level, 0);
}

#[test]
fn pictures_are_cut_to_the_area() {
    let f = fixture("picture");
    let never = AtomicBool::new(false);
    for style in [Style::Textured, Style::MapColours] {
        let mut j = job(&f);
        j.style = style;
        let (rgb, l) = still(&f.r, &j, 3, &never).unwrap().unwrap();
        assert_eq!((l.width, l.height), (320, 160));
        assert_eq!(rgb.len(), 320 * 160 * 3);
        // Chunk 0 is the left half, chunk 1 the right half.
        assert_eq!(colour(&rgb, 320, 5, 5), 'r');
        assert_eq!(colour(&rgb, 320, 159, 159), 'r');
        assert_eq!(colour(&rgb, 320, 160, 0), 'g');
        assert_eq!(colour(&rgb, 320, 319, 159), 'g');
        let (rgb, _) = still(&f.r, &j, 1, &never).unwrap().unwrap();
        assert_eq!(colour(&rgb, 320, 160, 0), '.');
    }
}

#[test]
fn days_without_a_change_are_left_out() {
    let f = fixture("days");
    let days =
        |j: &ExportJob| -> Vec<u32> { pick_days(&f.r, j).unwrap().iter().map(|d| d.day).collect() };
    let mut j = job(&f);
    assert_eq!(days(&j), [1, 3]);
    j.days.skip_unchanged = false;
    assert_eq!(days(&j), [1, 2, 3]);
    j.days.step = 5;
    assert_eq!(days(&j), [1, 3]);
    j.days.from = 2;
    j.days.to = 2;
    assert_eq!(days(&j), [2]);
    let built = changed_area(&f.r, &job_view()).unwrap();
    assert_eq!(built, Some(Area::new(0, 0, 511, 511)));

    // An old world archived again lands at the end and is not part of the timelapse.
    let old = f.root.join("Day_2__again");
    world(&old, &["minecraft:green"]);
    ingest_world_dir(&f.root.join("store"), &old, "Day_2__again").unwrap();
    f.r.reload_sources();
    j.days = Days::default();
    assert_eq!(days(&j), [1, 3]);
    j.days.out_of_order = true;
    assert_eq!(days(&j), [1, 3, 4]);
}

fn job_view() -> super::View {
    super::View {
        day: 3,
        base: None,
        dim: "minecraft:overworld".into(),
        lo: -64,
        hi: 319,
        ghost: false,
    }
}

#[test]
fn images_and_web_view() {
    let f = fixture("outputs");
    let never = AtomicBool::new(false);
    let mut j = job(&f);
    j.images = Some(ImageFormat::Png);
    j.web = true;
    let mut steps = Vec::new();
    let s = export(&f.r, &j, &never, |p| steps.push((p.done, p.total))).unwrap();
    assert_eq!((s.frames, s.web_days, s.cancelled), (2, 2, false));
    assert_eq!(steps.last(), Some(&(4, 4)));
    let frames = &s.outputs[0];
    assert!(frames.join("day_0001.png").is_file());
    assert!(!frames.join("day_0002.png").exists());
    assert!(frames.join("day_0003.png").is_file());

    // A second run draws nothing anew and counts the same.
    let written = std::fs::metadata(frames.join("day_0003.png"))
        .unwrap()
        .modified()
        .unwrap();
    let again = export(&f.r, &j, &never, |_| {}).unwrap();
    assert_eq!(again.frames, 2);
    assert_eq!(
        std::fs::metadata(frames.join("day_0003.png"))
            .unwrap()
            .modified()
            .unwrap(),
        written
    );

    // Every tile the web view names is there.
    let web = s.outputs[1].parent().unwrap();
    let data = std::fs::read_to_string(web.join("data.js")).unwrap();
    let data: serde_json::Value = serde_json::from_str(
        data.trim()
            .trim_start_matches("window.MAP = ")
            .trim_end_matches(';'),
    )
    .unwrap();
    let mut named = 0;
    for day in data["days"].as_array().unwrap() {
        for name in day["set"].as_object().unwrap().values() {
            let name = name.as_str().unwrap();
            assert!(web
                .join("tiles")
                .join(&name[..2])
                .join(format!("{name}.png"))
                .is_file());
            named += 1;
        }
    }
    assert!(named > 0);
    assert!(!std::fs::read_to_string(web.join("core.js"))
        .unwrap()
        .contains("\nexport "));
    // The store's tile cache did not grow.
    assert!(!f.root.join("store").join("tiles").exists());
}

#[test]
fn a_cancelled_export_says_so() {
    let f = fixture("cancel");
    let mut j = job(&f);
    j.images = Some(ImageFormat::Jpeg);
    let s = export(&f.r, &j, &AtomicBool::new(true), |_| {}).unwrap();
    assert!(s.cancelled && s.outputs.is_empty());
}
