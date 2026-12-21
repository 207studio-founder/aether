use base64::Engine as _;
use std::path::PathBuf;

pub struct MediaAttachments {
    pub blocks: Vec<(String, String)>,
    pub notes: Vec<String>,
}

fn probe_video_duration_secs(path: &std::path::Path) -> f64 {
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            &path.to_string_lossy(),
        ])
        .output();
    if let Ok(o) = out {
        if o.status.success() {
            if let Ok(sec) = String::from_utf8_lossy(&o.stdout).trim().parse::<f64>() {
                if sec.is_finite() && sec > 0.0 {
                    return sec;
                }
            }
        }
    }
    10.0
}

fn compress_video_skydive_grid(path: &std::path::Path) -> Result<(String, usize, f64), String> {
    let duration_s = probe_video_duration_secs(path);
    let tmp = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
    let delta_pattern = tmp.path().join("delta_%04d.png");
    let delta_out = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-i",
            &path.to_string_lossy(),
            "-vf",
            "fps=2,mpdecimate=hi=64*12:lo=64*5:frac=0.15",
            "-fps_mode",
            "vfr",
            &delta_pattern.to_string_lossy(),
        ])
        .output()
        .map_err(|e| format!("spawn ffmpeg for delta dedup: {e}"))?;
    if !delta_out.status.success() {
        let err = String::from_utf8_lossy(&delta_out.stderr);
        return Err(format!("ffmpeg delta dedup failed: {}", err.trim()));
    }

    let mut deltas: Vec<PathBuf> = std::fs::read_dir(tmp.path())
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .map(|n| n.starts_with("delta_") && n.ends_with(".png"))
                .unwrap_or(false)
        })
        .collect();
    deltas.sort();
    let delta_count = deltas.len();

    let grid_path = tmp.path().join("grid.jpg");
    if delta_count == 0 {
        let sample_fps = (9.0 / duration_s.max(0.5)).clamp(0.1, 30.0);
        let vf = format!(
            "fps={sample_fps:.4},scale=480:270:force_original_aspect_ratio=decrease,pad=480:270:(ow-iw)/2:(oh-ih)/2:color=0x0b1020,tile=3x3:padding=6:margin=6:color=0x1e293b"
        );
        let out = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-i",
                &path.to_string_lossy(),
                "-vf",
                &vf,
                "-frames:v",
                "1",
                "-q:v",
                "3",
                &grid_path.to_string_lossy(),
            ])
            .output()
            .map_err(|e| format!("spawn ffmpeg fallback grid: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("ffmpeg fallback failed: {}", err.trim()));
        }
    } else {
        let picked: Vec<PathBuf> = if delta_count <= 9 {
            deltas
        } else {
            (0..9)
                .map(|i| deltas[(i * (delta_count - 1)) / 8].clone())
                .collect()
        };
        for (idx, src) in picked.iter().enumerate() {
            let dst = tmp.path().join(format!("pick_{idx:02}.png"));
            std::fs::copy(src, &dst).map_err(|e| format!("copy delta frame: {e}"))?;
        }
        let cols = picked.len().clamp(1, 3);
        let rows = picked.len().div_ceil(cols).clamp(1, 3);
        let tile_vf = format!(
            "scale=480:270:force_original_aspect_ratio=decrease,pad=480:270:(ow-iw)/2:(oh-ih)/2:color=0x0b1020,tile={cols}x{rows}:padding=6:margin=6:color=0x1e293b"
        );
        let pick_pattern = tmp.path().join("pick_%02d.png");
        let out = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-i",
                &pick_pattern.to_string_lossy(),
                "-vf",
                &tile_vf,
                "-frames:v",
                "1",
                "-q:v",
                "3",
                &grid_path.to_string_lossy(),
            ])
            .output()
            .map_err(|e| format!("spawn ffmpeg tile grid: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("ffmpeg tile grid failed: {}", err.trim()));
        }
    }

    let bytes = std::fs::read(&grid_path).map_err(|e| format!("read temporal delta grid: {e}"))?;
    Ok((
        base64::engine::general_purpose::STANDARD.encode(bytes),
        delta_count.max(1),
        duration_s,
    ))
}

pub fn load_media_attachments(
    paths: &[PathBuf],
    provider: &str,
) -> Result<MediaAttachments, String> {
    let mut media = Vec::new();
    let mut notes = Vec::new();
    for path in paths {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "png" | "jpg" | "jpeg" | "webp" | "gif" => {
                let raw_mime = match ext.as_str() {
                    "jpg" | "jpeg" => "image/jpeg",
                    "webp" => "image/webp",
                    "gif" => "image/gif",
                    _ => "image/png",
                };
                let (mime, bytes) = compress_image_if_needed(path, raw_mime)?;
                media.push((
                    mime,
                    base64::engine::general_purpose::STANDARD.encode(bytes),
                ));
            }
            "mp4" | "mov" | "webm" | "mkv" => {
                let meta = std::fs::metadata(path)
                    .map_err(|e| format!("stat attachment {}: {e}", path.display()))?;
                if provider == "google" && meta.len() <= 18 * 1024 * 1024 {
                    let mime = match ext.as_str() {
                        "mov" => "video/quicktime",
                        "webm" => "video/webm",
                        _ => "video/mp4",
                    };
                    let bytes = std::fs::read(path)
                        .map_err(|e| format!("read video {}: {e}", path.display()))?;
                    media.push((
                        mime.to_string(),
                        base64::engine::general_purpose::STANDARD.encode(bytes),
                    ));
                } else {
                    let (b64, delta_count, duration_s) = compress_video_skydive_grid(path)?;
                    media.push(("image/jpeg".to_string(), b64));
                    let name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("video");
                    notes.push(format!(
                        "[attached video {name}: {duration_s:.1}s -> Skydive delta-dedup ({delta_count} unique visual states) packed into 1 single temporal delta grid (left-to-right, top-to-bottom); use ffmpeg -ss <t> via sh for full-res zoom if needed]"
                    ));
                }
            }
            _ => {
                return Err(format!("unsupported attachment extension: {}", path.display()));
            }
        }
    }
    Ok(MediaAttachments {
        blocks: media,
        notes,
    })
}

fn compress_image_if_needed(path: &std::path::Path, raw_mime: &str) -> Result<(String, Vec<u8>), String> {
    const TARGET_BYTES: usize = 1024 * 1024;
    const HARD_LIMIT_BYTES: usize = 4 * 1024 * 1024;
    let bytes = std::fs::read(path)
        .map_err(|e| format!("read attachment {}: {e}", path.display()))?;
    if bytes.len() <= TARGET_BYTES {
        return Ok((raw_mime.to_string(), bytes));
    }

    if let Ok(tmp) = tempfile::tempdir() {
        let dst = tmp.path().join("compressed.jpg");
        #[cfg(target_os = "macos")]
        {
            if let Ok(out) = std::process::Command::new("sips")
                .args([
                    "-Z",
                    "2048",
                    "-s",
                    "format",
                    "jpeg",
                    "-s",
                    "formatOptions",
                    "82",
                    &path.to_string_lossy(),
                    "--out",
                    &dst.to_string_lossy(),
                ])
                .output()
            {
                if out.status.success() {
                    if let Ok(cbytes) = std::fs::read(&dst) {
                        if !cbytes.is_empty() && cbytes.len() <= HARD_LIMIT_BYTES && cbytes.len() < bytes.len() {
                            return Ok(("image/jpeg".to_string(), cbytes));
                        }
                    }
                }
            }
        }
        if let Ok(out) = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-i",
                &path.to_string_lossy(),
                "-vf",
                "scale='min(2048,iw)':-2",
                "-q:v",
                "4",
                &dst.to_string_lossy(),
            ])
            .output()
        {
            if out.status.success() {
                if let Ok(cbytes) = std::fs::read(&dst) {
                    if !cbytes.is_empty() && cbytes.len() <= HARD_LIMIT_BYTES && cbytes.len() < bytes.len() {
                        return Ok(("image/jpeg".to_string(), cbytes));
                    }
                }
            }
        }
    }

    if bytes.len() <= HARD_LIMIT_BYTES {
        return Ok((raw_mime.to_string(), bytes));
    }
    Err(format!(
        "image attachment {} exceeds 4MB limit and could not be compressed",
        path.display()
    ))
}
