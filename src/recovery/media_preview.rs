//! Optional system decoders read the recovered extents through a pipe. No
//! temporary copy is ever placed on the disk being recovered.
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::found::{Format, FoundFile};
use super::preview::{Preview, bgra, read};
use super::reader::ByteSource;

struct Tools {
    ffmpeg: Option<PathBuf>,
    ffplay: Option<PathBuf>,
    pdftoppm: Option<PathBuf>,
}
fn tools() -> &'static Tools {
    static TOOLS: OnceLock<Tools> = OnceLock::new();
    TOOLS.get_or_init(|| {
        let find = |name: &str| {
            let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
            let cwd = std::env::current_dir().ok();
            std::env::split_paths(&std::env::var_os("PATH")?)
                .filter(|d| d.is_absolute() && Some(d) != cwd.as_ref())
                .map(|d| d.join(&name))
                .filter_map(|p| p.canonicalize().ok())
                .find(|p| p.is_file() && trusted_decoder(p))
        };
        Tools {
            ffmpeg: find("ffmpeg"),
            ffplay: find("ffplay"),
            pdftoppm: find("pdftoppm"),
        }
    })
}

// Recovery may run elevated. Only launch system-installed decoders in that case.
fn trusted_decoder(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if unsafe { libc::geteuid() } != 0 {
            return true;
        }
        path.ancestors().all(|p| {
            p.metadata()
                .is_ok_and(|m| m.uid() == 0 && m.mode() & 0o022 == 0)
        })
    }
    #[cfg(windows)]
    {
        if !crate::recovery::is_elevated() {
            return true;
        }
        ["ProgramFiles", "ProgramFiles(x86)"]
            .into_iter()
            .filter_map(std::env::var_os)
            .filter_map(|p| PathBuf::from(p).canonicalize().ok())
            .any(|base| path.starts_with(base))
    }
}

fn demuxer(f: Format) -> Option<&'static str> {
    use Format::*;
    Some(match f {
        Mp4 | Mov | M4v | ThreeGp | M4a | Avif | Heic => "mov",
        Mkv | Webm => "matroska",
        Avi => "avi",
        Mp3 => "mp3",
        Wav => "wav",
        _ => return None,
    })
}

pub fn has_image(f: Format) -> bool {
    if f == Format::Pdf {
        return tools().pdftoppm.is_some();
    }
    f.kind() != super::Kind::Audio && demuxer(f).is_some() && tools().ffmpeg.is_some()
}

pub fn can_play(f: Option<Format>) -> bool {
    f.is_some_and(|f| {
        matches!(f.kind(), super::Kind::Video | super::Kind::Audio) && demuxer(f).is_some()
    }) && tools().ffplay.is_some()
}

fn command(path: &PathBuf) -> Command {
    let mut cmd = Command::new(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd.stdin(Stdio::piped()).stderr(Stdio::null());
    cmd
}

fn stream(file: &FoundFile, source: &dyn ByteSource, mut out: impl Write, limit: u64) {
    let mut pos = 0;
    let end = file.size().0.min(limit);
    while pos < end {
        let Some(bytes) = read(file, source, pos, (end - pos).min(256 << 10) as usize) else {
            break;
        };
        if bytes.is_empty() || out.write_all(&bytes).is_err() {
            break;
        }
        pos += bytes.len() as u64;
    }
}

pub fn play(file: &FoundFile, source: &dyn ByteSource) -> Result<(), String> {
    let path = tools().ffplay.as_ref().ok_or("FFplay unavailable")?;
    let format = file.format.and_then(demuxer).ok_or("Unsupported media")?;
    let mut child = command(path)
        .args([
            "-autoexit",
            "-loglevel",
            "error",
            "-protocol_whitelist",
            "pipe",
            "-f",
            format,
            "-i",
            "pipe:0",
        ])
        .stdout(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(input) = child.stdin.take() {
        stream(file, source, input, u64::MAX);
    }
    if child.wait().map_err(|e| e.to_string())?.success() {
        Ok(())
    } else {
        Err("FFplay could not play this recovered stream.".into())
    }
}

pub fn thumbnail(file: &FoundFile, source: &dyn ByteSource, side: u32) -> Option<Preview> {
    let f = file.format?;
    if !has_image(f) {
        return None;
    }
    let side = side.clamp(1, 1024);
    let mut cmd = if f == Format::Pdf {
        let mut cmd = command(tools().pdftoppm.as_ref()?);
        cmd.args([
            "-f",
            "1",
            "-l",
            "1",
            "-singlefile",
            "-scale-to",
            &side.to_string(),
            "-png",
            "-",
        ]);
        cmd
    } else {
        let mut cmd = command(tools().ffmpeg.as_ref()?);
        cmd.args([
            "-nostdin",
            "-loglevel",
            "error",
            "-protocol_whitelist",
            "pipe",
            "-f",
            demuxer(f)?,
            "-i",
            "pipe:0",
            "-an",
            "-frames:v",
            "1",
            "-vf",
            &format!("scale={side}:{side}:force_original_aspect_ratio=decrease"),
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "pipe:1",
        ]);
        cmd
    };
    let mut child = cmd.stdout(Stdio::piped()).spawn().ok()?;
    let input = child.stdin.take()?;
    let output = child.stdout.take()?;
    let png = std::thread::scope(|scope| {
        scope.spawn(move || stream(file, source, input, 64 << 20));
        let reader = scope.spawn(move || {
            let mut bytes = Vec::new();
            output.take(8 << 20).read_to_end(&mut bytes).ok()?;
            Some(bytes)
        });
        let start = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return reader.join().ok().flatten(),
                Ok(Some(_)) => return None,
                Ok(None) if start.elapsed() < Duration::from_secs(10) => {
                    std::thread::sleep(Duration::from_millis(25))
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
    })?;
    let image = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
        .ok()?
        .to_rgba8();
    Some(Preview {
        image: bgra(image),
        date: None,
        pixels: None,
    })
}
