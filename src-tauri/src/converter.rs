use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tauri::{command, AppHandle, Emitter};
use walkdir::WalkDir;

type Pages = std::sync::Arc<Vec<Vec<u8>>>;

#[derive(Default)]
pub struct BookCache(Mutex<Vec<(PathBuf, Pages)>>);

impl BookCache {
    const CAPACITY: usize = 3;

    fn get_or_load(&self, path: &Path) -> Result<Pages, String> {
        if let Some((_, pages)) = self.lock().iter().find(|(p, _)| p == path) {
            return Ok(pages.clone());
        }
        let pages = Pages::new(extract_images_from_cbz(path)?);
        let mut entries = self.lock();
        entries.retain(|(p, _)| p != path);
        if entries.len() >= Self::CAPACITY {
            entries.remove(0);
        }
        entries.push((path.to_path_buf(), pages.clone()));
        Ok(pages)
    }

    fn invalidate(&self, path: &Path) {
        self.lock().retain(|(p, _)| p != path);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(PathBuf, Pages)>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}
pub struct ConvertCancel(pub AtomicBool);

fn device_profile(device: &str) -> (u32, u32) {
    match device {
        "optimize" => (2048, 2048),
        "pdf-optimize" => (1500, 1500),
        _ => (1072, 1448),
    }
}

/// Natural (human) order comparison: numeric runs compared by value, not
/// lexicographically, so `2.jpg` sorts before `10.jpg`. Text runs compared
/// case-insensitively. Keeps page order correct for non-zero-padded archives.
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let mut ai = a.chars().peekable();
    let mut bi = b.chars().peekable();
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ca), Some(cb)) => {
                if ca.is_ascii_digit() && cb.is_ascii_digit() {
                    let mut na = String::new();
                    while let Some(c) = ai.peek().copied() {
                        if !c.is_ascii_digit() { break; }
                        na.push(c);
                        ai.next();
                    }
                    let mut nb = String::new();
                    while let Some(c) = bi.peek().copied() {
                        if !c.is_ascii_digit() { break; }
                        nb.push(c);
                        bi.next();
                    }
                    let ta = na.trim_start_matches('0');
                    let tb = nb.trim_start_matches('0');
                    let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                    if ord != Ordering::Equal { return ord; }
                    // Equal value: fewer leading zeros first, for stable order.
                    let ord = na.len().cmp(&nb.len());
                    if ord != Ordering::Equal { return ord; }
                } else {
                    let ord = ca
                        .to_ascii_lowercase()
                        .cmp(&cb.to_ascii_lowercase())
                        .then_with(|| ca.cmp(&cb));
                    if ord != Ordering::Equal { return ord; }
                    ai.next();
                    bi.next();
                }
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ConvertOptions {
    pub input_path: String,
    pub output_dir: String,
    pub quality: u8,
    pub contrast: bool,
    pub no_split: bool,
    pub device: String,
    #[serde(default)]
    pub skip_existing: bool,
    #[serde(default)]
    pub preserve_color: bool,
    #[serde(default)]
    pub min_resolution: u32,
    #[serde(default)]
    pub max_image_dim: u32,
}

#[derive(Debug, Serialize, Clone)]
pub struct ConvertProgress {
    pub current: usize,
    pub total: usize,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct ConvertResult {
    pub output_path: String,
    pub output_size: String,
    pub input_size: String,
    pub input_bytes: usize,
    pub output_bytes: usize,
    pub title: String,
    pub elapsed: String,
    pub skipped: bool,
    pub skip_reason: String,
}

#[derive(Debug, Serialize)]
pub struct BookInfo {
    pub page_count: usize,
    pub file_size: String,
    pub title: String,
}

#[derive(Debug, Serialize)]
pub struct BookPage {
    pub image: String,
    pub page: usize,
    pub page_count: usize,
}

#[command]
pub async fn check_is_dir(path: String) -> bool {
    PathBuf::from(&path).is_dir()
}

#[command]
pub async fn list_comics(dir: String) -> Result<Vec<String>, String> {
    let dir = PathBuf::from(&dir);
    if !dir.is_dir() {
        return Err("Not a directory".to_string());
    }
    let exts = ["cbr", "cbz", "rar", "zip", "pdf"];
    let mut comics: Vec<String> = WalkDir::new(&dir)
        .into_iter()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let path = entry.path();
            if !path.is_file() {
                return None;
            }
            let ext = path.extension()?.to_str()?.to_lowercase();
            if exts.contains(&ext.as_str()) {
                Some(path.to_string_lossy().to_string())
            } else {
                None
            }
        })
        .collect();
    comics.sort_by(|a, b| natural_cmp(a, b));
    Ok(comics)
}

fn extract_images_from_cbz(path: &Path) -> Result<Vec<Vec<u8>>, String> {
    let mut archive = open_zip(path)?;
    let mut names = zip_image_names(&mut archive);
    names.sort_by(|a, b| natural_cmp(a, b));

    let mut images = Vec::new();
    for name in &names {
        if let Ok(mut file) = archive.by_name(name) {
            let mut buf = Vec::new();
            if file.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                images.push(buf);
            }
        }
    }
    Ok(images)
}

#[command]
pub async fn get_book_info(
    path: String,
    cache: tauri::State<'_, BookCache>,
) -> Result<BookInfo, String> {
    let path = PathBuf::from(&path);
    let meta = fs::metadata(&path).map_err(|e| format!("Cannot read: {e}"))?;
    let title = path.file_stem().unwrap_or_default().to_string_lossy().to_string();
    let images = cache.get_or_load(&path)?;
    Ok(BookInfo {
        page_count: images.len(),
        file_size: format_size(meta.len() as usize),
        title,
    })
}

#[command]
pub async fn get_book_page(
    path: String,
    page: usize,
    cache: tauri::State<'_, BookCache>,
) -> Result<BookPage, String> {
    let path = PathBuf::from(&path);
    let images = cache.get_or_load(&path)?;

    if images.is_empty() {
        return Err("No images found".to_string());
    }

    let idx = page.min(images.len() - 1);
    let mime = match image_ext_from_bytes(&images[idx]) {
        "png" => "image/png",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "webp" => "image/webp",
        _ => "image/jpeg",
    };
    let b64 = {
        let encoded = base64::engine::general_purpose::STANDARD.encode(&images[idx]);
        format!("data:{mime};base64,{encoded}")
    };

    Ok(BookPage {
        image: b64,
        page: idx,
        page_count: images.len(),
    })
}

fn detect_archive_type(path: &Path) -> &'static str {
    if let Ok(mut f) = fs::File::open(path) {
        let mut buf = [0u8; 8];
        let n = f.read(&mut buf).unwrap_or(0);
        if n >= 4 && buf[0] == 0x50 && buf[1] == 0x4B {
            return "zip";
        }
        if n >= 7 && &buf[0..7] == b"Rar!\x1a\x07\x00" {
            return "rar";
        }
        if n >= 8 && &buf[0..8] == b"Rar!\x1a\x07\x01\x00" {
            return "rar";
        }
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    match ext.as_str() {
        "cbz" | "zip" => "zip",
        "cbr" | "rar" => "rar",
        _ => "unknown",
    }
}

fn is_zip_out_of_order(names: &[String]) -> bool {
    let mut sorted = names.to_vec();
    sorted.sort_by(|a, b| natural_cmp(a, b));
    names != sorted
}


fn rar_image_names(input_path: &Path) -> Result<Vec<String>, String> {
    let list = unrar::Archive::new(input_path)
        .open_for_listing()
        .map_err(|e| format!("Cannot open CBR: {e}"))?;
    let mut names = Vec::new();
    for header in list {
        let header = header.map_err(|e| format!("Cannot read CBR: {e}"))?;
        let name = header.filename.to_string_lossy().to_string();
        if header.is_file() && is_image_ext(&name.to_lowercase()) {
            names.push(name);
        }
    }
    Ok(names)
}

fn rar_for_each_image(
    input_path: &Path,
    wanted: Option<&std::collections::HashSet<String>>,
    mut sink: impl FnMut(Vec<u8>),
) -> Result<(), String> {
    let mut archive = unrar::Archive::new(input_path)
        .open_for_processing()
        .map_err(|e| format!("Cannot open CBR: {e}"))?;
    while let Some(header) = archive
        .read_header()
        .map_err(|e| format!("Cannot read CBR: {e}"))?
    {
        let entry = header.entry();
        let name = entry.filename.to_string_lossy().to_string();
        let take = entry.is_file()
            && is_image_ext(&name.to_lowercase())
            && wanted.is_none_or(|w| w.contains(&name));
        archive = if take {
            let (data, rest) = header
                .read()
                .map_err(|e| format!("Cannot extract {name} from CBR: {e}"))?;
            if !data.is_empty() {
                sink(data);
            }
            rest
        } else {
            header.skip().map_err(|e| format!("Cannot read CBR: {e}"))?
        };
    }
    Ok(())
}

/// Run a child process to completion while honoring the cancel flag: polls
/// for exit and kills the child if a cancel is requested mid-render. Returns
/// whether the process exited successfully.
fn run_with_cancel(
    mut cmd: std::process::Command,
    cancel: &AtomicBool,
    tool: &str,
) -> Result<bool, String> {
    let mut child = cmd
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to run {tool}: {e}"))?;
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Cancelled".to_string());
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.success()),
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
            Err(e) => return Err(format!("{tool} failed: {e}")),
        }
    }
}

fn render_pdf_to_dir(input_path: &Path, dest_dir: &Path, cancel: &AtomicBool) -> Result<usize, String> {
    #[cfg(windows)]
    hide_console_window();

    if let Some(mutool) = find_tool(&[
        "/opt/homebrew/bin/mutool",
        "/usr/local/bin/mutool",
        "mutool",
    ]) {
        let pattern = dest_dir.join("page_%04d.png");
        let mut cmd = std::process::Command::new(&mutool);
        cmd.args(["draw", "-o"])
            .arg(&pattern)
            .args(["-r", "150"])
            .arg(input_path);
        if run_with_cancel(cmd, cancel, "mutool")? {
            return collect_rendered_images(dest_dir);
        }
    }

    if let Some(pdftoppm) = find_tool(&[
        "/opt/homebrew/bin/pdftoppm",
        "/usr/local/bin/pdftoppm",
        "pdftoppm",
    ]) {
        let prefix = dest_dir.join("page");
        let mut cmd = std::process::Command::new(&pdftoppm);
        cmd.args(["-png", "-r", "150"])
            .arg(input_path)
            .arg(&prefix);
        if run_with_cancel(cmd, cancel, "pdftoppm")? {
            return collect_rendered_images(dest_dir);
        }
    }

    Err("No PDF renderer found — install mupdf-tools or poppler".to_string())
}

fn find_tool(candidates: &[&str]) -> Option<PathBuf> {
    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for &name in candidates {
                if let Some(basename) = Path::new(name).file_name() {
                    let base_str = basename.to_string_lossy();
                    let names: Vec<std::ffi::OsString> = if !base_str.contains('.') {
                        vec![basename.to_os_string(), std::ffi::OsString::from(format!("{base_str}.exe"))]
                    } else {
                        vec![basename.to_os_string()]
                    };
                    for n in &names {
                        let p = dir.join(n);
                        if p.exists() {
                            return Some(p);
                        }
                        let p = dir.join("resources").join(n);
                        if p.exists() {
                            return Some(p);
                        }
                    }
                }
            }
        }
    }

    for &name in candidates {
        let p = PathBuf::from(name);
        if p.is_absolute() && p.exists() {
            return Some(p);
        }
        if std::process::Command::new(name)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
        {
            return Some(p);
        }
    }
    None
}

fn collect_rendered_images(dir: &Path) -> Result<usize, String> {
    let mut images: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("Cannot read dir: {e}"))?
        .filter_map(|e| {
            let path = e.ok()?.path();
            let ext = path.extension()?.to_str()?.to_lowercase();
            if ["png", "jpg", "jpeg", "ppm"].contains(&ext.as_str()) {
                Some(path)
            } else {
                None
            }
        })
        .collect();

    if images.is_empty() {
        return Err("PDF rendering produced no images".to_string());
    }

    images.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    let count = images.len();
    for (i, img_path) in images.iter().enumerate() {
        let ext = img_path.extension().and_then(|e| e.to_str()).unwrap_or("png");
        let tmp_name = format!("__tmp_{:04}.{ext}", i);
        let _ = fs::rename(img_path, dir.join(&tmp_name));
    }
    for i in 0..count {
        let pattern = format!("__tmp_{:04}.", i);
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.filter_map(|e| e.ok()) {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with(&pattern) {
                    let ext = entry.path().extension().and_then(|e| e.to_str()).unwrap_or("png").to_string();
                    let _ = fs::rename(entry.path(), dir.join(format!("{:04}.{ext}", i)));
                    break;
                }
            }
        }
    }
    Ok(count)
}

fn peek_image_dimensions(raw: &[u8]) -> Option<(u32, u32)> {
    use image::ImageReader;
    use std::io::Cursor;
    ImageReader::new(Cursor::new(raw))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

fn check_source_quality(input_path: &Path, target: u32, split: bool) -> Option<(u32, u32, bool)> {
    use std::io::Read;

    let peek_mid = |buf: &[u8]| -> Option<(u32, u32, bool)> {
        let (w, h) = peek_image_dimensions(buf)?;
        // Match process_image_split: a page is only halved when it is wide
        // enough (w > h * 5/4), not merely landscape (w > h).
        let will_split = split && w > h * 5 / 4;
        let effective_w = if will_split { w / 2 } else { w };
        let too_small = target > 0 && (effective_w < target || h < target);
        if too_small {
            Some((w, h, will_split))
        } else {
            None
        }
    };

    let archive_type = detect_archive_type(input_path);
    if archive_type == "zip" {
        let mut archive = open_zip(input_path).ok()?;
        let mut names = zip_image_names(&mut archive);
        names.sort_by(|a, b| natural_cmp(a, b));
        if names.is_empty() { return None; }
        let mid = names.len() / 2;
        let mut file = archive.by_name(&names[mid]).ok()?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).ok()?;
        peek_mid(&buf)
    } else if archive_type == "rar" {
        let mut names = rar_image_names(input_path).ok()?;
        names.sort_by(|a, b| natural_cmp(a, b));
        let mid = names.get(names.len() / 2)?.clone();
        let wanted = std::collections::HashSet::from([mid]);
        let mut data = None;
        rar_for_each_image(input_path, Some(&wanted), |buf| data = Some(buf)).ok()?;
        peek_mid(&data?)
    } else {
        None
    }
}

fn check_optimize_savings(
    input_path: &Path,
    width: u32,
    height: u32,
    quality: u8,
    contrast: bool,
    grayscale: bool,
) -> Option<String> {
    use std::io::Read;

    let archive_type = detect_archive_type(input_path);
    let sample_count = 5usize;

    let samples: Vec<(usize, Vec<u8>)> = if archive_type == "zip" {
        let mut archive = open_zip(input_path).ok()?;
        let mut names = zip_image_names(&mut archive);
        names.sort_by(|a, b| natural_cmp(a, b));
        if names.is_empty() { return None; }
        let indices = pick_sample_indices(names.len(), sample_count);
        indices.iter().filter_map(|&i| {
            let mut file = archive.by_name(&names[i]).ok()?;
            let compressed = file.compressed_size() as usize;
            let mut buf = Vec::new();
            file.read_to_end(&mut buf).ok()?;
            Some((compressed, buf))
        }).collect()
    } else if archive_type == "rar" {
        let mut names = rar_image_names(input_path).ok()?;
        names.sort_by(|a, b| natural_cmp(a, b));
        if names.is_empty() { return None; }
        let wanted: std::collections::HashSet<String> = pick_sample_indices(names.len(), sample_count)
            .into_iter()
            .map(|i| names[i].clone())
            .collect();
        let mut samples = Vec::new();
        rar_for_each_image(input_path, Some(&wanted), |buf| samples.push((buf.len(), buf))).ok()?;
        samples
    } else {
        return None;
    };

    if samples.is_empty() { return None; }

    let mut total_source: usize = 0;
    let mut total_encoded: usize = 0;
    let mut fmt_counts: HashMap<String, usize> = HashMap::new();

    for (source_size, buf) in &samples {
        let fmt = image_ext_from_bytes(buf);
        *fmt_counts.entry(fmt.to_string()).or_insert(0) += 1;
        let img = match decode_image(buf) {
            Ok(img) => img,
            Err(_) => continue,
        };
        let resize = img.width() > width || img.height() > height;
        let encoded = match encode_image(img, width, height, quality, contrast, grayscale, resize) {
            Ok(e) => e,
            Err(_) => continue,
        };
        total_source += source_size;
        total_encoded += encoded.len();
    }

    if total_source == 0 { return None; }

    let ratio_pct = total_encoded * 100 / total_source;
    let savings_pct = 100usize.saturating_sub(ratio_pct);
    if savings_pct < 15 {
        let dominant_fmt = fmt_counts.iter().max_by_key(|(_, c)| *c).map(|(f, _)| f.as_str()).unwrap_or("?");
        Some(format!("already compact ({dominant_fmt}, ~{savings_pct}% savings across {}/{} samples)", samples.len(), sample_count))
    } else {
        None
    }
}

fn open_zip(path: &Path) -> Result<zip::ZipArchive<fs::File>, String> {
    let file = fs::File::open(path).map_err(|e| format!("Cannot read: {e}"))?;
    zip::ZipArchive::new(file).map_err(|e| format!("Cannot open CBZ: {e}"))
}

fn zip_image_names(archive: &mut zip::ZipArchive<fs::File>) -> Vec<String> {
    (0..archive.len())
        .filter_map(|i| {
            let name = archive.by_index(i).ok()?.name().ok()?.to_string();
            is_image_ext(&name.to_lowercase()).then_some(name)
        })
        .collect()
}

fn is_image_ext(s: &str) -> bool {
    matches!(s.rsplit('.').next().unwrap_or(""),
        "jpg" | "jpeg" | "png" | "webp" | "bmp" | "gif" | "tif" | "tiff")
}

fn pick_sample_indices(total: usize, count: usize) -> Vec<usize> {
    let n = count.min(total);
    (0..n).map(|i| i * total / n).collect()
}

fn decode_image(raw: &[u8]) -> Result<image::DynamicImage, String> {
    use image::ImageReader;
    use std::io::Cursor;
    ImageReader::new(Cursor::new(raw))
        .with_guessed_format()
        .map_err(|e| format!("Image format error: {e}"))?
        .decode()
        .map_err(|e| format!("Decode error: {e}"))
}

fn encode_image(
    img: image::DynamicImage,
    width: u32,
    height: u32,
    quality: u8,
    contrast: bool,
    grayscale: bool,
    resize: bool,
) -> Result<Vec<u8>, String> {
    use image::imageops::FilterType;
    use std::io::Cursor;

    let filter = if width >= 2048 { FilterType::Triangle } else { FilterType::CatmullRom };
    let img = if resize && (img.width() > width || img.height() > height) {
        img.resize(width, height, filter)
    } else {
        img
    };
    let img = if grayscale {
        image::DynamicImage::ImageLuma8(img.to_luma8())
    } else {
        img
    };
    let img = if contrast {
        if grayscale {
            image::DynamicImage::ImageLuma8(image::imageops::contrast(&img.to_luma8(), 20.0))
        } else {
            image::DynamicImage::ImageRgba8(image::imageops::contrast(&img.to_rgba8(), 20.0))
        }
    } else {
        img
    };

    let mut jpeg_buf = Cursor::new(Vec::new());
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_buf, quality);
    img.write_with_encoder(encoder)
        .map_err(|e| format!("JPEG encode error: {e}"))?;
    Ok(jpeg_buf.into_inner())
}

struct PageSettings {
    width: u32,
    height: u32,
    quality: u8,
    contrast: bool,
    grayscale: bool,
    resize: bool,
    split: bool,
}

fn process_image_split(raw: &[u8], s: &PageSettings) -> Result<Vec<Vec<u8>>, String> {
    let img = decode_image(raw)?;
    let (w, h) = (img.width(), img.height());
    let pages = if s.split && w > h * 5 / 4 {
        let mid = w / 2;
        vec![img.crop_imm(0, 0, mid, h), img.crop_imm(mid, 0, w - mid, h)]
    } else {
        vec![img]
    };
    pages.into_iter()
        .map(|page| encode_image(page, s.width, s.height, s.quality, s.contrast, s.grayscale, s.resize))
        .collect()
}

fn write_pages_cbz(
    raw_images: &[Vec<u8>],
    settings: &PageSettings,
    output_path: &Path,
    cancel: &AtomicBool,
    app: &AppHandle,
) -> Result<(), String> {
    use rayon::prelude::*;
    use std::io::Write;

    if raw_images.is_empty() {
        return Err("No images found".to_string());
    }
    let total = raw_images.len();
    emit_progress(app, 0, total, &format!("Processing 0/{total}"));

    let done = std::sync::atomic::AtomicUsize::new(0);
    let processed: Vec<Result<Vec<Vec<u8>>, String>> = raw_images.par_iter()
        .map(|raw| {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".to_string());
            }
            let result = process_image_split(raw, settings);
            let n = done.fetch_add(1, Ordering::Relaxed) + 1;
            emit_progress(app, n, total, &format!("Processing {n}/{total}"));
            result
        })
        .collect();

    let out_file = fs::File::create(output_path).map_err(|e| format!("Cannot create output: {e}"))?;
    let mut zip_writer = zip::ZipWriter::new(out_file);
    let zip_options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored);

    let mut page_idx = 0;
    for (i, result) in processed.into_iter().enumerate() {
        let pages = result?;
        emit_progress(app, i + 1, total, &format!("Writing {}/{total}", i + 1));
        for jpeg_data in pages {
            zip_writer.start_file(format!("{:04}.jpg", page_idx), zip_options)
                .map_err(|e| format!("ZIP write error: {e}"))?;
            zip_writer.write_all(&jpeg_data)
                .map_err(|e| format!("ZIP write error: {e}"))?;
            page_idx += 1;
        }
    }

    zip_writer.finish().map_err(|e| format!("ZIP finalize error: {e}"))?;
    Ok(())
}

fn read_rendered_pages(dir: &Path, cancel: &AtomicBool) -> Result<Vec<Vec<u8>>, String> {
    let mut images: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("Cannot read directory: {e}"))?
        .filter_map(|e| {
            let path = e.ok()?.path();
            let ext = path.extension()?.to_str()?.to_lowercase();
            (is_image_ext(&ext) || ext == "ppm").then_some(path)
        })
        .collect();
    images.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    images.iter()
        .map(|p| {
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".to_string());
            }
            fs::read(p).map_err(|e| format!("Cannot read image: {e}"))
        })
        .collect()
}

#[command]
pub async fn get_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[command]
pub async fn cancel_convert(cancel: tauri::State<'_, ConvertCancel>) -> Result<(), String> {
    cancel.0.store(true, Ordering::Relaxed);
    Ok(())
}

#[command]
pub async fn reset_cancel(cancel: tauri::State<'_, ConvertCancel>) -> Result<(), String> {
    cancel.0.store(false, Ordering::Relaxed);
    Ok(())
}

fn read_archive_pages(input_path: &Path, cancel: &AtomicBool, app: &AppHandle) -> Result<Vec<Vec<u8>>, String> {
    use std::io::Read;

    let mut pages = Vec::new();
    match detect_archive_type(input_path) {
        "zip" => {
            let mut archive = open_zip(input_path)?;
            let mut names = zip_image_names(&mut archive);
            if is_zip_out_of_order(&names) {
                emit_progress(app, 0, 1, "Source archive had out-of-order pages, reordering...");
            }
            names.sort_by(|a, b| natural_cmp(a, b));
            for name in &names {
                if cancel.load(Ordering::Relaxed) {
                    return Err("Cancelled".to_string());
                }
                let mut file = archive.by_name(name).map_err(|e| format!("Cannot read {name}: {e}"))?;
                let mut buf = Vec::new();
                file.read_to_end(&mut buf).map_err(|e| format!("Read error: {e}"))?;
                pages.push(buf);
            }
        }
        "rar" => rar_for_each_image(input_path, None, |buf| pages.push(buf))?,
        other => return Err(format!("Unsupported archive format: {other}")),
    }
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".to_string());
    }
    Ok(pages)
}

fn optimize_pdf_file(
    input_path: &Path,
    output_path: &Path,
    quality: u8,
    grayscale: bool,
    max_dim: u32,
    cancel: &AtomicBool,
    app: &AppHandle,
) -> Result<(), String> {
    // Cheap metadata read (~50ms even on huge PDFs) so the slow full load that
    // follows shows the page count instead of looking hung. lopdf's full load
    // is single-threaded and uncancellable; a large book can take many seconds.
    let page_hint = lopdf::Document::load_metadata(input_path)
        .map(|m| m.page_count)
        .unwrap_or(0);
    if page_hint >= 500 {
        emit_progress(app, 0, 1, &format!("Loading PDF ({page_hint} pages, this can take a while)..."));
    } else {
        emit_progress(app, 0, 1, "Loading PDF...");
    }

    let mut doc = lopdf::Document::load(input_path)
        .map_err(|e| format!("Cannot load PDF: {e}"))?;

    // lopdf only decrypts RC4 revisions 2-3, not AES-256 (rev 5/6). Encrypted
    // image streams would decode as garbage and silently optimize nothing, so
    // decrypt via mutool into a temp PDF first, then optimize that. Keep the
    // temp dir alive (`_decrypt_tmp`) until the function returns.
    let _decrypt_tmp;
    if doc.trailer.get(b"Encrypt").is_ok() {
        emit_progress(app, 0, 1, "Decrypting PDF...");
        let mutool = find_tool(&[
            "/opt/homebrew/bin/mutool",
            "/usr/local/bin/mutool",
            "mutool",
        ])
        .ok_or("PDF is encrypted and mutool (mupdf-tools) is unavailable to decrypt it")?;

        let dir = tempfile::TempDir::new().map_err(|e| format!("Cannot create temp dir: {e}"))?;
        let decrypted = dir.path().join("decrypted.pdf");
        let mut cmd = std::process::Command::new(&mutool);
        cmd.arg("convert").arg("-o").arg(&decrypted).arg(input_path);
        if !run_with_cancel(cmd, cancel, "mutool")? {
            return Err("Failed to decrypt PDF (mutool convert failed)".to_string());
        }
        doc = lopdf::Document::load(&decrypted)
            .map_err(|e| format!("Cannot load decrypted PDF: {e}"))?;
        _decrypt_tmp = Some(dir);
    } else {
        _decrypt_tmp = None;
    }

    let image_ids: Vec<lopdf::ObjectId> = doc
        .objects
        .iter()
        .filter_map(|(id, obj)| {
            if let lopdf::Object::Stream(stream) = obj {
                let subtype = stream
                    .dict
                    .get(b"Subtype")
                    .ok()
                    .and_then(|o| o.as_name().ok())
                    .unwrap_or(b"");
                if subtype == b"Image" {
                    return Some(*id);
                }
            }
            None
        })
        .collect();

    let total = image_ids.len();
    if total == 0 {
        doc.save(output_path).map_err(|e| format!("Cannot save PDF: {e}"))?;
        return Ok(());
    }

    emit_progress(app, 0, total, &format!("Found {total} images in PDF"));

    let mut optimized = 0usize;
    let mut saved_bytes: i64 = 0;

    for (i, id) in image_ids.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".to_string());
        }

        match recompress_pdf_image(&mut doc, *id, quality, grayscale, max_dim) {
            Ok(diff) if diff > 0 => {
                optimized += 1;
                saved_bytes += diff;
            }
            _ => {}
        }

        emit_progress(app, i + 1, total, &format!("Optimizing {}/{total}", i + 1));
    }

    emit_progress(
        app,
        total,
        total,
        &format!(
            "Saving PDF ({optimized} images optimized, saved ~{})",
            format_size(saved_bytes.max(0) as usize)
        ),
    );

    doc.save(output_path).map_err(|e| format!("Cannot save PDF: {e}"))?;
    Ok(())
}

fn recompress_pdf_image(
    doc: &mut lopdf::Document,
    id: lopdf::ObjectId,
    quality: u8,
    grayscale: bool,
    max_dim: u32,
) -> Result<i64, String> {
    let (width, height, filter_bytes, bpc, cs_name, original_len) = {
        let stream = match doc.objects.get(&id) {
            Some(lopdf::Object::Stream(s)) => s,
            _ => return Err("Not a stream".to_string()),
        };

        let w = stream
            .dict
            .get(b"Width")
            .ok()
            .and_then(|o| o.as_i64().ok())
            .filter(|&v| v > 0 && v <= 65535)
            .unwrap_or(0) as u32;
        let h = stream
            .dict
            .get(b"Height")
            .ok()
            .and_then(|o| o.as_i64().ok())
            .filter(|&v| v > 0 && v <= 65535)
            .unwrap_or(0) as u32;
        let filter = stream
            .dict
            .get(b"Filter")
            .ok()
            .and_then(|o| o.as_name().ok())
            .map(|n| n.to_vec());
        let bpc = stream
            .dict
            .get(b"BitsPerComponent")
            .ok()
            .and_then(|o| o.as_i64().ok())
            .unwrap_or(8) as u32;
        let cs = stream
            .dict
            .get(b"ColorSpace")
            .ok()
            .and_then(|o| o.as_name().ok())
            .map(|n| n.to_vec());

        (w, h, filter, bpc, cs, stream.content.len())
    };

    if width < 64 || height < 64 {
        return Ok(0);
    }

    let filter_name = filter_bytes.as_deref();

    let img = match filter_name {
        Some(b"DCTDecode") => {
            let jpeg_data = match doc.objects.get(&id) {
                Some(lopdf::Object::Stream(s)) => s.content.clone(),
                _ => return Err("Not a stream".to_string()),
            };
            decode_image(&jpeg_data)?
        }
        Some(b"FlateDecode") => {
            if bpc != 8 {
                return Err(format!("Unsupported BPC: {bpc}"));
            }
            let channels: u32 = match cs_name.as_deref() {
                Some(b"DeviceRGB") => 3,
                Some(b"DeviceGray") => 1,
                _ => return Err("Unsupported color space".to_string()),
            };

            let raw = {
                let stream = match doc.objects.get(&id) {
                    Some(lopdf::Object::Stream(s)) => s,
                    _ => return Err("Not a stream".to_string()),
                };
                let mut cloned = stream.clone();
                let _ = cloned.decompress();
                cloned.content
            };

            let expected = (width as usize)
                .checked_mul(height as usize)
                .and_then(|x| x.checked_mul(channels as usize))
                .ok_or_else(|| "Image dimensions overflow".to_string())?;
            if raw.len() < expected {
                return Err("Data too short".to_string());
            }

            if channels == 3 {
                image::DynamicImage::ImageRgb8(
                    image::RgbImage::from_raw(width, height, raw[..expected].to_vec())
                        .ok_or("Cannot create RGB image")?,
                )
            } else {
                image::DynamicImage::ImageLuma8(
                    image::GrayImage::from_raw(width, height, raw[..expected].to_vec())
                        .ok_or("Cannot create gray image")?,
                )
            }
        }
        _ => return Err("Unsupported filter".to_string()),
    };

    let needs_resize = max_dim > 0 && (img.width() > max_dim || img.height() > max_dim);
    let (new_w, new_h) = if needs_resize {
        let ratio =
            (max_dim as f64 / img.width() as f64).min(max_dim as f64 / img.height() as f64);
        (
            (img.width() as f64 * ratio).round().max(1.0) as u32,
            (img.height() as f64 * ratio).round().max(1.0) as u32,
        )
    } else {
        (img.width(), img.height())
    };

    let encoded = encode_image(img, max_dim, max_dim, quality, false, grayscale, needs_resize)?;

    if encoded.len() >= original_len {
        return Ok(0);
    }

    let diff = original_len as i64 - encoded.len() as i64;

    if let Some(lopdf::Object::Stream(ref mut s)) = doc.objects.get_mut(&id) {
        let new_len = encoded.len();
        s.content = encoded;
        // Keep /Length in sync with the replaced content, else strict readers
        // (Preview, Adobe) flag "stream Length incorrect".
        s.dict.set("Length", lopdf::Object::Integer(new_len as i64));
        s.dict.set("Filter", lopdf::Object::Name(b"DCTDecode".to_vec()));
        s.dict.remove(b"DecodeParms");
        if needs_resize {
            s.dict
                .set("Width", lopdf::Object::Integer(new_w as i64));
            s.dict
                .set("Height", lopdf::Object::Integer(new_h as i64));
        }
        if grayscale {
            s.dict.set(
                "ColorSpace",
                lopdf::Object::Name(b"DeviceGray".to_vec()),
            );
        }
        s.allows_compression = false;
    }

    Ok(diff)
}

#[command]
pub async fn convert_comic(
    app: AppHandle,
    options: ConvertOptions,
    cache: tauri::State<'_, BookCache>,
    cancel: tauri::State<'_, ConvertCancel>,
) -> Result<ConvertResult, String> {
    let input_path = PathBuf::from(&options.input_path);
    let output_dir = fs::canonicalize(&options.output_dir)
        .unwrap_or_else(|_| PathBuf::from(&options.output_dir));

    let title = input_path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .trim_end_matches('.')
        .trim()
        .to_string();

    let (dev_w, dev_h) = device_profile(&options.device);
    let is_optimize = options.device == "optimize" || options.device == "pdf-optimize";

    let output_ext = if options.device == "pdf-optimize" { "pdf" } else { "cbz" };
    let suffix = if is_optimize { "optimized" } else { "converted" };
    let base_name = format!("{title}_{suffix}");
    let expected_output = output_dir.join(format!("{base_name}.{output_ext}"));

    if options.skip_existing && expected_output.exists() {
        let output_bytes = fs::metadata(&expected_output).map(|m| m.len() as usize).unwrap_or(0);
        let input_bytes = fs::metadata(&input_path).map(|m| m.len() as usize).unwrap_or(0);
        return Ok(ConvertResult {
            output_path: expected_output.to_string_lossy().to_string(),
            output_size: format_size(output_bytes),
            input_size: format_size(input_bytes),
            input_bytes,
            output_bytes,
            title,
            elapsed: "0.0s".to_string(),
            skipped: true,
            skip_reason: "exists".to_string(),
        });
    }

    let expected_output = if expected_output.exists() {
        let mut counter = 1;
        loop {
            let candidate = output_dir.join(format!("{base_name}_{counter}.{output_ext}"));
            if !candidate.exists() {
                break candidate;
            }
            counter += 1;
            if counter > 9999 {
                return Err("Too many files with the same name in output folder".to_string());
            }
        }
    } else {
        expected_output
    };

    let quality = options.quality.clamp(1, 100);
    let input_bytes = fs::metadata(&input_path).map(|m| m.len() as usize).unwrap_or(0);
    let input_size = format_size(input_bytes);

    let progress_verb = if is_optimize { "Optimizing" } else { "Converting" };
    emit_progress(&app, 0, 1, &format!("{progress_verb}..."));
    let start = std::time::Instant::now();

    let ext = input_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let is_pdf = ext == "pdf";

    let min_res = options.min_resolution;
    let split = !options.no_split;
    if !is_pdf {
        if let Some((src_w, src_h, will_split)) = check_source_quality(&input_path, min_res, split) {
            let reason = if will_split {
                format!("low res after split ({}/2 x {src_h})", src_w)
            } else {
                format!("low res ({src_w}x{src_h})")
            };
            emit_progress(&app, 0, 1, &format!("Skipped: {reason}"));
            return Ok(ConvertResult {
                output_path: input_path.to_string_lossy().to_string(),
                output_size: String::new(),
                input_size,
                input_bytes,
                output_bytes: 0,
                title,
                elapsed: "0.0s".to_string(),
                skipped: true,
                skip_reason: reason,
            });
        }
    }

    let grayscale = if is_optimize { !options.preserve_color } else { true };

    if is_optimize && !is_pdf {
        if let Some(reason) = check_optimize_savings(
            &input_path, dev_w, dev_h, quality, options.contrast, grayscale,
        ) {
            emit_progress(&app, 0, 1, &format!("Skipped: {reason}"));
            return Ok(ConvertResult {
                output_path: input_path.to_string_lossy().to_string(),
                output_size: String::new(),
                input_size,
                input_bytes,
                output_bytes: 0,
                title,
                elapsed: "0.0s".to_string(),
                skipped: true,
                skip_reason: reason,
            });
        }
    }

    if cancel.0.load(Ordering::Relaxed) {
        return Err("Cancelled".to_string());
    }

    let output_path = if options.device == "pdf-optimize" {
        if !is_pdf {
            return Err("PDF Optimize only works with PDF files".to_string());
        }
        let pdf_path = expected_output.clone();
        let max_dim = if options.max_image_dim > 0 { options.max_image_dim } else { dev_w };
        optimize_pdf_file(&input_path, &pdf_path, quality, grayscale, max_dim, &cancel.0, &app)
            .inspect_err(|_| { let _ = fs::remove_file(&pdf_path); })?;
        pdf_path
    } else {
        let cbz_path = expected_output.clone();
        let raw_pages = if is_pdf {
            let tmp_dir = tempfile::TempDir::new()
                .map_err(|e| format!("Cannot create temp dir: {e}"))?;
            emit_progress(&app, 0, 1, "Rendering PDF...");
            render_pdf_to_dir(&input_path, tmp_dir.path(), &cancel.0)?;
            read_rendered_pages(tmp_dir.path(), &cancel.0)?
        } else {
            read_archive_pages(&input_path, &cancel.0, &app)?
        };
        let settings = PageSettings {
            width: dev_w,
            height: dev_h,
            quality,
            contrast: options.contrast,
            grayscale,
            resize: true,
            split: !options.no_split,
        };
        write_pages_cbz(&raw_pages, &settings, &cbz_path, &cancel.0, &app)
            .inspect_err(|_| { let _ = fs::remove_file(&cbz_path); })?;
        cbz_path
    };

    cache.invalidate(&output_path);

    let output_bytes = fs::metadata(&output_path).map(|m| m.len() as usize).unwrap_or(0);
    let output_size = format_size(output_bytes);

    let duration = start.elapsed();
    let elapsed = if duration.as_secs() >= 60 {
        format!("{}m {:.1}s", duration.as_secs() / 60, duration.as_secs_f64() % 60.0)
    } else {
        format!("{:.1}s", duration.as_secs_f64())
    };

    emit_progress(&app, 1, 1, "Done!");

    Ok(ConvertResult {
        output_path: output_path.to_string_lossy().to_string(),
        output_size,
        input_size,
        input_bytes,
        output_bytes,
        title,
        elapsed,
        skipped: false,
        skip_reason: String::new(),
    })
}

#[cfg(windows)]
fn hide_console_window() {
    use std::sync::Once;

    static INIT: Once = Once::new();
    INIT.call_once(|| unsafe {
        winapi::AllocConsole();
        let hwnd = winapi::GetConsoleWindow();
        if !hwnd.is_null() {
            winapi::ShowWindow(hwnd, 0);
        }
    });
}

#[cfg(windows)]
mod winapi {
    extern "system" {
        pub fn AllocConsole() -> i32;
        pub fn GetConsoleWindow() -> *mut std::ffi::c_void;
        pub fn ShowWindow(hwnd: *mut std::ffi::c_void, cmd: i32) -> i32;
    }
}

fn image_ext_from_bytes(data: &[u8]) -> &'static str {
    if data.len() >= 3 && data[0] == 0xFF && data[1] == 0xD8 && data[2] == 0xFF {
        "jpg"
    } else if data.len() >= 4 && data[0..4] == [0x89, 0x50, 0x4E, 0x47] {
        "png"
    } else if data.len() >= 6 && (&data[0..6] == b"GIF87a" || &data[0..6] == b"GIF89a") {
        "gif"
    } else if data.len() >= 2 && data[0] == 0x42 && data[1] == 0x4D {
        "bmp"
    } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        "webp"
    } else {
        "jpg"
    }
}

fn emit_progress(app: &AppHandle, current: usize, total: usize, message: &str) {
    let _ = app.emit(
        "convert-progress",
        ConvertProgress {
            current,
            total,
            message: message.to_string(),
        },
    );
}

fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0)
    } else {
        format!("{:.1} GB", bytes as f64 / 1024.0 / 1024.0 / 1024.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_size_bytes() {
        assert_eq!(format_size(500), "500 B");
    }

    #[test]
    fn natural_cmp_orders_pages_numerically() {
        let mut v = vec![
            "10.jpg".to_string(),
            "2.jpg".to_string(),
            "1.jpg".to_string(),
            "11.jpg".to_string(),
        ];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, vec!["1.jpg", "2.jpg", "10.jpg", "11.jpg"]);
    }

    #[test]
    fn natural_cmp_handles_prefixes_and_padding() {
        let mut v = vec![
            "page-9.png".to_string(),
            "page-10.png".to_string(),
            "page-1.png".to_string(),
        ];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, vec!["page-1.png", "page-9.png", "page-10.png"]);
        let mut p = vec!["0002.jpg".to_string(), "0001.jpg".to_string()];
        p.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(p, vec!["0001.jpg", "0002.jpg"]);
    }

    #[test]
    fn format_size_kilobytes() {
        assert_eq!(format_size(2048), "2.0 KB");
    }

    #[test]
    fn format_size_megabytes() {
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 MB");
    }

    fn fixture_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("test_comic.cbz")
    }

    #[test]
    fn extract_images_from_cbz_returns_nonempty_pages() {
        let images = extract_images_from_cbz(&fixture_path()).unwrap();
        assert!(images.len() >= 4, "expected at least 4 images, got {}", images.len());
        for img in &images {
            assert!(!img.is_empty());
        }
    }

    #[test]
    fn extract_cbz_orders_pages_naturally() {
        use std::io::Write;
        // Scrambled archive order, distinct gray per page; natural sort must
        // yield reading order 1, 2, 10 (not lexical 1, 10, 2).
        let solid_jpeg = |luma: u8| -> Vec<u8> {
            let img = image::DynamicImage::ImageLuma8(image::GrayImage::from_pixel(
                128,
                128,
                image::Luma([luma]),
            ));
            encode_image(img, 4096, 4096, 90, false, true, false).unwrap()
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let cbz_path = tmp.path().join("order.cbz");
        let file = fs::File::create(&cbz_path).unwrap();
        let mut zip_writer = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);

        // (name, marker luma) — inserted out of natural order on purpose.
        for (name, luma) in [("10.jpg", 150u8), ("2.jpg", 90u8), ("1.jpg", 30u8)] {
            zip_writer.start_file(name, opts).unwrap();
            zip_writer.write_all(&solid_jpeg(luma)).unwrap();
        }
        zip_writer.finish().unwrap();

        let extracted = extract_images_from_cbz(&cbz_path).unwrap();
        assert_eq!(extracted.len(), 3);

        let markers: Vec<u8> = extracted
            .iter()
            .map(|raw| decode_image(raw).unwrap().to_luma8().get_pixel(64, 64).0[0])
            .collect();
        // Reading order 1(30), 2(90), 10(150) → markers strictly ascending.
        assert!(
            markers[0] < markers[1] && markers[1] < markers[2],
            "pages not in natural order; markers={markers:?}"
        );
        assert!((markers[0] as i16 - 30).abs() < 10, "page 1 marker off: {}", markers[0]);
        assert!((markers[1] as i16 - 90).abs() < 10, "page 2 marker off: {}", markers[1]);
        assert!((markers[2] as i16 - 150).abs() < 10, "page 10 marker off: {}", markers[2]);
    }

    #[test]
    fn split_threshold_matches_aspect_ratio() {
        // process_image_split halves a page only when w > h * 5/4 (1.25:1),
        // the same threshold check_source_quality uses.
        let make = |w: u32, h: u32| -> Vec<u8> {
            let img = image::DynamicImage::ImageLuma8(image::GrayImage::from_pixel(
                w,
                h,
                image::Luma([128]),
            ));
            encode_image(img, 8192, 8192, 80, false, true, false).unwrap()
        };

        let settings = |split| PageSettings {
            width: 600, height: 800, quality: 80, contrast: false, grayscale: true, resize: false, split,
        };
        let wide = make(300, 200);
        let pages = process_image_split(&wide, &settings(true)).unwrap();
        assert_eq!(pages.len(), 2, "1.5:1 page should split");

        let mild = make(220, 200);
        let pages = process_image_split(&mild, &settings(true)).unwrap();
        assert_eq!(pages.len(), 1, "1.1:1 page should not split");

        let pages = process_image_split(&wide, &settings(false)).unwrap();
        assert_eq!(pages.len(), 1, "split=false should never split");
    }

    #[test]
    fn image_ext_detection() {
        assert_eq!(image_ext_from_bytes(&[0xFF, 0xD8, 0xFF, 0xE0]), "jpg");
        assert_eq!(image_ext_from_bytes(&[0x89, 0x50, 0x4E, 0x47]), "png");
        assert_eq!(image_ext_from_bytes(b"GIF87a"), "gif");
        assert_eq!(image_ext_from_bytes(b"GIF89a"), "gif");
        assert_eq!(image_ext_from_bytes(&[0x42, 0x4D, 0x00]), "bmp");
        assert_eq!(image_ext_from_bytes(b"GIF"), "jpg"); // too short = fallback
        assert_eq!(image_ext_from_bytes(&[0x00]), "jpg"); // unknown = fallback
    }

    #[test]
    fn device_profile_values() {
        assert_eq!(device_profile("kobo-clara-hd"), (1072, 1448));
        assert_eq!(device_profile("optimize"), (2048, 2048));
        assert_eq!(device_profile("pdf-optimize"), (1500, 1500));
        assert_eq!(device_profile("unknown"), (1072, 1448));
    }

    #[test]
    fn encode_image_handles_quality_bounds() {
        // Exercises the real encoder at the clamp boundaries (1 and 100),
        // not the std `clamp` fn. A gradient makes quality actually matter.
        let make = || {
            let mut b = image::GrayImage::new(64, 64);
            for (x, y, p) in b.enumerate_pixels_mut() {
                *p = image::Luma([((x * 5 + y * 3) % 256) as u8]);
            }
            image::DynamicImage::ImageLuma8(b)
        };
        let low = encode_image(make(), 64, 64, 1, false, true, false).unwrap();
        let high = encode_image(make(), 64, 64, 100, false, true, false).unwrap();
        assert!(!low.is_empty() && !high.is_empty());
        assert_eq!(image_ext_from_bytes(&low), "jpg");
        assert!(
            high.len() > low.len(),
            "q100 ({}) should exceed q1 ({})",
            high.len(),
            low.len()
        );
    }

    #[test]
    fn format_size_zero() {
        assert_eq!(format_size(0), "0 B");
    }

    #[test]
    fn format_size_gigabytes() {
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.0 GB");
    }

    #[test]
    fn optimize_skips_already_compact_source() {
        use std::io::Write;
        // Already-q10 pages: re-encoding at the same quality is near-idempotent,
        // so projected savings stay under the 15% skip threshold.
        let tmp = tempfile::TempDir::new().unwrap();
        let cbz_path = tmp.path().join("compact.cbz");
        let file = fs::File::create(&cbz_path).unwrap();
        let mut zip_writer = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);

        // High-frequency gradient so JPEG yields a non-trivial payload (not a
        // degenerate flat image the encoder could crush further).
        let mut img = image::GrayImage::new(256, 256);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Luma([((x * 7 + y * 13) % 256) as u8]);
        }
        let dynimg = image::DynamicImage::ImageLuma8(img);
        let page = encode_image(dynimg, 2048, 2048, 10, false, true, false).unwrap();

        for i in 0..5 {
            zip_writer.start_file(format!("{i:02}.jpg"), opts).unwrap();
            zip_writer.write_all(&page).unwrap();
        }
        zip_writer.finish().unwrap();

        let result = check_optimize_savings(&cbz_path, 2048, 2048, 10, false, true);
        assert!(
            result.is_some(),
            "already-compact q10 source should skip; got {result:?}"
        );
    }


}
