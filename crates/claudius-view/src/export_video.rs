//! Pictures piped into ffmpeg.

use super::export::{Layout, VideoOptions};
use super::tiles::Res;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread::JoinHandle;

/// Encoder, its arguments and the file ending for a picture of this long side. H.264 stops at 4k,
/// and H.265 players at 8k.
pub fn codec(size: u32) -> (&'static str, &'static [&'static str], &'static str) {
    if size <= 3840 {
        (
            "libx264",
            &["-crf", "18", "-preset", "medium", "-pix_fmt", "yuv420p"],
            "mp4",
        )
    } else if size <= 7680 {
        (
            "libx265",
            &[
                "-crf", "20", "-preset", "medium", "-pix_fmt", "yuv420p", "-tag:v", "hvc1",
            ],
            "mp4",
        )
    } else {
        (
            "prores_ks",
            &["-profile:v", "3", "-pix_fmt", "yuv422p10le"],
            "mov",
        )
    }
}

/// A command that opens no console window.
pub fn quiet(program: &Path) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

/// A video being written. Dropped before [`Video::finish`], ffmpeg is stopped and the file removed.
pub(crate) struct Video {
    child: Child,
    input: Option<ChildStdin>,
    errors: Option<JoinHandle<String>>,
    file: PathBuf,
    finished: bool,
}

impl Video {
    pub(crate) fn start(
        options: &VideoOptions,
        l: &Layout,
        size: u32,
        dir: &Path,
        name: &str,
    ) -> Res<Self> {
        let (encoder, args, ending) = codec(size);
        let file = dir.join(format!("{name}.{ending}"));
        let mut child = quiet(&options.ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-s"])
            .arg(format!("{}x{}", l.width, l.height))
            .arg("-r")
            .arg(options.fps.max(1).to_string())
            .args(["-i", "-", "-c:v", encoder])
            .args(args)
            .arg(&file)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("could not start {}: {e}", options.ffmpeg.display()))?;
        let input = child.stdin.take();
        let errors = child.stderr.take().map(|mut out| {
            std::thread::spawn(move || {
                let mut text = String::new();
                let _ = out.read_to_string(&mut text);
                text
            })
        });
        Ok(Self {
            child,
            input,
            errors,
            file,
            finished: false,
        })
    }

    fn failure(&mut self) -> String {
        self.input = None;
        let status = self.child.wait().map(|s| s.to_string()).unwrap_or_default();
        let text = self
            .errors
            .take()
            .and_then(|t| t.join().ok())
            .unwrap_or_default();
        let mut lines: Vec<&str> = text.lines().rev().take(6).collect();
        lines.reverse();
        format!("ffmpeg failed ({status}): {}", lines.join(" | "))
    }

    pub(crate) fn frame(&mut self, rgb: &[u8]) -> Res<()> {
        let written = self
            .input
            .as_mut()
            .is_some_and(|i| i.write_all(rgb).is_ok());
        if written {
            Ok(())
        } else {
            Err(self.failure().into())
        }
    }

    pub(crate) fn finish(mut self) -> Res<PathBuf> {
        self.input = None;
        if !self.child.wait()?.success() {
            return Err(self.failure().into());
        }
        self.finished = true;
        Ok(self.file.clone())
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        if !self.finished {
            self.input = None;
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_file(&self.file);
        }
    }
}
