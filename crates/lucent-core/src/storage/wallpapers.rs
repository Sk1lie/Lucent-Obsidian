//! Native wallpaper library stored in `%APPDATA%\lucent-obsidian\wallpapers\` with cached thumbnails in
//! `%APPDATA%\lucent-obsidian\wallpaper_thumbs\` and metadata under SQLite kv key `wallpapers_library`.
//!
//! Also supports discovering and importing compatible video/image items from local Steam Workshop
//! Wallpaper Engine subscriptions (`steamapps\workshop\content\431960`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

static STEAM_IMPORT_BUSY: AtomicBool = AtomicBool::new(false);

use image::imageops::FilterType;
use serde::{Deserialize, Serialize};

use super::db::{Db, data_dir};

pub const KV_LIBRARY: &str = "wallpapers_library";
/// Max size for a custom WGSL shader file (2 MB).
pub const MAX_SHADER_BYTES: u64 = 2 * 1024 * 1024;
/// Max size for a single wallpaper file copied into AppData (2 GB).
pub const MAX_WALLPAPER_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Videos at or below this threshold can be buffered in RAM for zero disk I/O loops (64 MB).
pub const RAM_BUFFER_THRESHOLD_BYTES: u64 = 64 * 1024 * 1024;
/// Thumbnail target dimensions (16:9).
pub const THUMB_W: u32 = 320;
pub const THUMB_H: u32 = 180;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WallpaperKind {
    Video,
    Shader,
    AnimatedImage,
    StaticImage,
}

impl WallpaperKind {
    pub fn from_ext(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "mp4" | "webm" | "mov" | "m4v" => Some(Self::Video),
            "wgsl" => Some(Self::Shader),
            "gif" => Some(Self::AnimatedImage),
            "webp" => Some(Self::AnimatedImage), // static webp is handled smoothly too
            "png" | "jpg" | "jpeg" | "bmp" => Some(Self::StaticImage),
            _ => None,
        }
    }

    pub fn badge(self, file_name: &str) -> &'static str {
        match self {
            Self::Video => match file_name.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str() {
                "webm" => "WEBM",
                "mov" => "MOV",
                _ => "MP4",
            },
            Self::Shader => "WGSL",
            Self::AnimatedImage => {
                if file_name.to_ascii_lowercase().ends_with(".webp") { "WEBP" } else { "GIF" }
            }
            Self::StaticImage => "IMG",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WallpaperEntry {
    pub id: String,
    pub name: String,
    pub kind: WallpaperKind,
    /// File name inside `wallpapers/` (empty for built-in shaders).
    #[serde(default)]
    pub file_name: String,
    /// Thumbnail PNG file name inside `wallpaper_thumbs/` (may be empty if not generated yet).
    #[serde(default)]
    pub thumb_name: String,
    #[serde(default)]
    pub builtin: bool,
    #[serde(default)]
    pub added_at: i64,
    /// Optional Steam Workshop item ID so repeated imports don't duplicate items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workshop_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkshopImportReport {
    pub imported: usize,
    pub skipped_existing: usize,
    pub skipped_unsupported: usize,
    pub errors: Vec<String>,
}

pub fn wallpapers_dir() -> PathBuf {
    data_dir().join("wallpapers")
}

pub fn thumbs_dir() -> PathBuf {
    data_dir().join("wallpaper_thumbs")
}

/// Validates a managed file name so no path can escape the wallpapers or thumbs directory.
pub fn valid_managed_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

pub fn file_path(entry: &WallpaperEntry) -> Option<PathBuf> {
    if entry.builtin || !valid_managed_name(&entry.file_name) {
        return None;
    }
    Some(wallpapers_dir().join(&entry.file_name))
}

pub fn thumb_path(thumb_name: &str) -> Option<PathBuf> {
    valid_managed_name(thumb_name).then(|| thumbs_dir().join(thumb_name))
}

/// Built-in curated WGSL shaders bundled inside `lucent-wallpaper`.
pub fn builtins() -> Vec<WallpaperEntry> {
    [
        ("builtin:liquid-ribbon", "Liquid", "builtin-liquid-ribbon.png"),
        ("builtin:obsidian-liquid", "Obsidian Liquid", "builtin-obsidian-liquid.png"),
        ("builtin:aurora-flow", "Aurora Flow", "builtin-aurora-flow.png"),
        ("builtin:midnight-mesh", "Midnight Mesh", "builtin-midnight-mesh.png"),
        ("builtin:starfield-drift", "Starfield Drift", "builtin-starfield-drift.png"),
    ]
    .into_iter()
    .map(|(id, name, thumb)| WallpaperEntry {
        id: id.into(),
        name: name.into(),
        kind: WallpaperKind::Shader,
        file_name: String::new(),
        thumb_name: thumb.into(),
        builtin: true,
        added_at: 0,
        workshop_id: None,
    })
    .collect()
}

pub fn load_user_entries(db: &Db) -> Vec<WallpaperEntry> {
    let Some(raw) = db.kv_get(KV_LIBRARY) else { return Vec::new() };
    let Ok(values) = serde_json::from_str::<Vec<serde_json::Value>>(&raw) else { return Vec::new() };
    values
        .into_iter()
        .filter_map(|v| serde_json::from_value::<WallpaperEntry>(v).ok())
        .filter(|e| !e.builtin && valid_managed_name(&e.file_name) && wallpapers_dir().join(&e.file_name).is_file())
        .collect()
}

pub fn save_user_entries(db: &Db, items: &[WallpaperEntry]) -> Result<(), String> {
    let user_only: Vec<&WallpaperEntry> = items.iter().filter(|e| !e.builtin).collect();
    let json = serde_json::to_string(&user_only).map_err(|e| e.to_string())?;
    db.kv_set(KV_LIBRARY, &json).map_err(|e| e.to_string())
}

/// All wallpapers available to the user: curated built-in shaders followed by imported user items (newest first).
pub fn list(db: &Db) -> Vec<WallpaperEntry> {
    let mut out = builtins();
    let mut user = load_user_entries(db);
    user.sort_by(|a, b| b.added_at.cmp(&a.added_at));
    out.extend(user);
    out
}

/// Refine AnimatedImage vs StaticImage for WebP by inspecting its RIFF chunks.
fn refine_kind(ext: &str, path: &Path, kind: WallpaperKind) -> WallpaperKind {
    if ext == "webp" {
        if let Ok(mut f) = std::fs::File::open(path) {
            use std::io::Read;
            let mut head = [0u8; 64];
            if let Ok(n) = f.read(&mut head) {
                // Animated WebP carries an `ANIM` chunk or VP8X animation flag (bit 1 of byte 20).
                let is_anim = head[..n].windows(4).any(|w| w == b"ANIM")
                    || (n >= 21 && &head[12..16] == b"VP8X" && (head[20] & 0x02) != 0);
                if !is_anim {
                    return WallpaperKind::StaticImage;
                }
            }
        }
    }
    kind
}

/// Validate magic bytes (lightweight header read, never loads large videos into RAM).
fn validate_header(ext: &str, path: &Path) -> Result<(), String> {
    use std::io::Read;
    let meta = std::fs::metadata(path).map_err(|e| format!("Cannot read file: {e}"))?;
    if !meta.is_file() || meta.len() == 0 {
        return Err("Selected path is not a readable file".into());
    }
    if ext == "wgsl" {
        if meta.len() > MAX_SHADER_BYTES {
            return Err("Shader file is larger than 2 MB".into());
        }
        let text = std::fs::read_to_string(path).map_err(|_| "WGSL shader must be valid UTF-8 text".to_string())?;
        if !text.contains("@fragment") {
            return Err("WGSL shader must define a @fragment entry point".into());
        }
        return Ok(());
    }
    if meta.len() > MAX_WALLPAPER_BYTES {
        return Err("Wallpaper file is larger than 2 GB".into());
    }
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut head = [0u8; 32];
    let n = f.read(&mut head).map_err(|e| e.to_string())?;
    let b = &head[..n];
    let ok = match ext {
        "png" => b.starts_with(&[0x89, b'P', b'N', b'G']),
        "jpg" | "jpeg" => b.starts_with(&[0xFF, 0xD8, 0xFF]),
        "gif" => b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a"),
        "bmp" => b.starts_with(b"BM"),
        "webp" => b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP",
        "mp4" | "mov" | "m4v" => b.len() >= 12 && (&b[4..8] == b"ftyp" || &b[4..8] == b"moov" || &b[4..8] == b"mdat" || &b[4..8] == b"wide"),
        "webm" => b.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]),
        _ => false,
    };
    if !ok {
        return Err(format!("File header does not match .{ext}"));
    }
    Ok(())
}

/// Import a wallpaper file by streaming-copying it into `%APPDATA%\lucent-obsidian\wallpapers\`.
pub fn import_file(db: &Db, source: &Path) -> Result<WallpaperEntry, String> {
    let default_name = source
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Wallpaper")
        .to_string();
    import_file_with_meta(db, source, default_name, None, None)
}

pub fn import_file_with_meta(
    db: &Db,
    source: &Path,
    display_name: String,
    custom_preview: Option<&Path>,
    workshop_id: Option<String>,
) -> Result<WallpaperEntry, String> {
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let raw_kind = WallpaperKind::from_ext(&ext)
        .ok_or_else(|| format!("Unsupported wallpaper format: .{ext}"))?;
    validate_header(&ext, source)?;
    let kind = refine_kind(&ext, source, raw_kind);

    let wp_dir = wallpapers_dir();
    let th_dir = thumbs_dir();
    std::fs::create_dir_all(&wp_dir).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&th_dir).map_err(|e| e.to_string())?;

    let now = chrono::Utc::now().timestamp_micros();
    let id = format!("wp-{now}");
    let file_name = format!("{id}.{ext}");
    let dest = wp_dir.join(&file_name);
    // Streaming OS copy: never loads multi-hundred-MB 4K videos into RAM.
    std::fs::copy(source, &dest).map_err(|e| format!("Failed to copy wallpaper: {e}"))?;

    let thumb_name = format!("{id}.png");
    let thumb_dest = th_dir.join(&thumb_name);
    let has_thumb = generate_thumbnail(&dest, kind, custom_preview, &thumb_dest);

    let entry = WallpaperEntry {
        id,
        name: display_name,
        kind,
        file_name,
        thumb_name: if has_thumb { thumb_name } else { String::new() },
        builtin: false,
        added_at: now,
        workshop_id,
    };

    let mut entries = load_user_entries(db);
    entries.push(entry.clone());
    save_user_entries(db, &entries)?;
    Ok(entry)
}

/// Remove a user wallpaper from SQLite and delete both the copied file and its thumbnail.
pub fn delete_entry(db: &Db, id: &str) -> Result<bool, String> {
    let mut entries = load_user_entries(db);
    let Some(pos) = entries.iter().position(|e| e.id == id) else {
        return Ok(false);
    };
    let removed = entries.remove(pos);
    save_user_entries(db, &entries)?;
    if valid_managed_name(&removed.file_name) {
        let _ = std::fs::remove_file(wallpapers_dir().join(&removed.file_name));
    }
    if valid_managed_name(&removed.thumb_name) {
        let _ = std::fs::remove_file(thumbs_dir().join(&removed.thumb_name));
    }
    Ok(true)
}

/// Save a pre-rendered PNG thumbnail (e.g. offscreen shader preview) into `wallpaper_thumbs/`.
pub fn save_thumbnail_png(thumb_name: &str, png_bytes: &[u8]) -> Result<PathBuf, String> {
    if !valid_managed_name(thumb_name) {
        return Err("invalid thumbnail name".into());
    }
    let dir = thumbs_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(thumb_name);
    std::fs::write(&path, png_bytes).map_err(|e| e.to_string())?;
    Ok(path)
}

fn generate_thumbnail(file: &Path, kind: WallpaperKind, custom_preview: Option<&Path>, out_png: &Path) -> bool {
    if let Some(preview) = custom_preview {
        if preview.is_file() && resize_image_to_thumb(preview, out_png) {
            return true;
        }
    }
    match kind {
        WallpaperKind::StaticImage | WallpaperKind::AnimatedImage => resize_image_to_thumb(file, out_png),
        WallpaperKind::Video => extract_shell_thumbnail(file, out_png),
        WallpaperKind::Shader => false, // Generated via custom preview or GPU
    }
}

fn resize_image_to_thumb(src: &Path, out_png: &Path) -> bool {
    let Ok(img) = image::open(src) else { return false };
    let thumb = img.resize_to_fill(THUMB_W, THUMB_H, FilterType::Triangle);
    thumb.save_with_format(out_png, image::ImageFormat::Png).is_ok()
}

/// Uses Windows Shell's `IShellItemImageFactory` to extract a cached/hardware video thumbnail without spinning up a player.
fn extract_shell_thumbnail(src: &Path, out_png: &Path) -> bool {
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject,
        GetDIBits, GetObjectW, HGDIOBJ,
    };
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::UI::Shell::{IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_THUMBNAILONLY};
    use windows::core::HSTRING;

    unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let ok = (|| -> Option<bool> {
            let path = HSTRING::from(src.as_os_str());
            let factory: IShellItemImageFactory = SHCreateItemFromParsingName(&path, None).ok()?;
            let hbmp = factory
                .GetImage(SIZE { cx: THUMB_W as i32, cy: THUMB_H as i32 }, SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK)
                .ok()?;

            let mut bm = BITMAP::default();
            let got = GetObjectW(HGDIOBJ(hbmp.0), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut _));
            if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
                let _ = DeleteObject(HGDIOBJ(hbmp.0));
                return None;
            }
            let (w, h) = (bm.bmWidth as u32, bm.bmHeight as u32);
            let mut bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32), // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bgra = vec![0u8; (w * h * 4) as usize];
            let dc = CreateCompatibleDC(None);
            let lines = GetDIBits(dc, hbmp, 0, h, Some(bgra.as_mut_ptr() as *mut _), &mut bi, DIB_RGB_COLORS);
            let _ = DeleteDC(dc);
            let _ = DeleteObject(HGDIOBJ(hbmp.0));
            if lines == 0 {
                return None;
            }
            // Convert BGRA -> opaque RGBA
            for px in bgra.chunks_exact_mut(4) {
                px.swap(0, 2);
                px[3] = 255;
            }
            let img = image::RgbaImage::from_raw(w, h, bgra)?;
            let resized = image::DynamicImage::ImageRgba8(img).resize_to_fill(THUMB_W, THUMB_H, FilterType::Triangle);
            Some(resized.save_with_format(out_png, image::ImageFormat::Png).is_ok())
        })()
        .unwrap_or(false);
        if com.is_ok() {
            CoUninitialize();
        }
        ok
    }
}

/// Discover Steam library roots from Registry (`HKCU\Software\Valve\Steam\SteamPath`) and `libraryfolders.vdf`.
pub fn steam_workshop_dirs() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(steam) = read_steam_path() {
        roots.push(steam.clone());
        let vdf = steam.join("steamapps").join("libraryfolders.vdf");
        if let Ok(text) = std::fs::read_to_string(&vdf) {
            for path in parse_library_folders_vdf(&text) {
                if !roots.iter().any(|r| r.eq_ignore_ascii_case(&path)) {
                    roots.push(path);
                }
            }
        }
    }
    // Common fallback locations if registry lookup is unavailable.
    for fallback in [r"C:\Program Files (x86)\Steam", r"C:\Program Files\Steam"] {
        let p = PathBuf::from(fallback);
        if p.is_dir() && !roots.iter().any(|r| r.eq_ignore_ascii_case(&p)) {
            roots.push(p);
        }
    }
    roots
        .into_iter()
        .map(|r| r.join("steamapps").join("workshop").join("content").join("431960"))
        .filter(|p| p.is_dir())
        .collect()
}

trait PathEqAscii {
    fn eq_ignore_ascii_case(&self, other: &Path) -> bool;
}
impl PathEqAscii for PathBuf {
    fn eq_ignore_ascii_case(&self, other: &Path) -> bool {
        self.to_string_lossy().eq_ignore_ascii_case(&other.to_string_lossy())
    }
}

fn read_steam_path() -> Option<PathBuf> {
    use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, KEY_READ, REG_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW};
    use windows::core::w;
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, w!(r"Software\Valve\Steam"), Some(0), KEY_READ, &mut hkey).is_err() {
            return None;
        }
        let mut ty = REG_SZ;
        let mut buf = [0u16; 1024];
        let mut bytes = (buf.len() * 2) as u32;
        let ok = RegQueryValueExW(hkey, w!("SteamPath"), None, Some(&mut ty), Some(buf.as_mut_ptr() as *mut u8), Some(&mut bytes)).is_ok();
        let _ = RegCloseKey(hkey);
        if !ok || bytes < 2 {
            return None;
        }
        let len = (bytes as usize / 2).saturating_sub(1);
        let s = String::from_utf16_lossy(&buf[..len]).trim_end_matches('\0').replace('/', "\\");
        let p = PathBuf::from(s);
        p.is_dir().then_some(p)
    }
}

/// Extracts `"path"` values from Steam's `libraryfolders.vdf`.
pub fn parse_library_folders_vdf(vdf: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in vdf.lines() {
        let parts: Vec<&str> = line.split('"').collect();
        if parts.len() >= 4 && parts[1].eq_ignore_ascii_case("path") {
            let raw = parts[3].replace("\\\\", "\\");
            if !raw.is_empty() {
                out.push(PathBuf::from(raw));
            }
        }
    }
    out
}

/// Scan local Steam Workshop Wallpaper Engine folders (`431960`) and import all compatible video/image items.
pub fn import_steam_workshop(db: &Db) -> WorkshopImportReport {
    let mut report = WorkshopImportReport::default();
    if STEAM_IMPORT_BUSY.swap(true, Ordering::SeqCst) {
        report.errors.push("Steam Workshop import is already running…".into());
        return report;
    }
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            STEAM_IMPORT_BUSY.store(false, Ordering::SeqCst);
        }
    }
    let _guard = Guard;

    let dirs = steam_workshop_dirs();
    if dirs.is_empty() {
        report.errors.push("No local Steam Workshop folder for Wallpaper Engine (431960) was found.".into());
        return report;
    }

    // Clean up any duplicate workshop_id entries from earlier runs.
    let mut deduped = load_user_entries(db);
    let mut seen_ws: HashSet<String> = HashSet::new();
    let mut removed_dupes = false;
    deduped.retain(|e| {
        if let Some(ws) = &e.workshop_id {
            if !seen_ws.insert(ws.clone()) {
                if valid_managed_name(&e.file_name) {
                    let _ = std::fs::remove_file(wallpapers_dir().join(&e.file_name));
                }
                if valid_managed_name(&e.thumb_name) {
                    let _ = std::fs::remove_file(thumbs_dir().join(&e.thumb_name));
                }
                removed_dupes = true;
                return false;
            }
        }
        true
    });
    if removed_dupes {
        let _ = save_user_entries(db, &deduped);
    }

    for root in dirs {
        let Ok(entries) = std::fs::read_dir(&root) else { continue };
        for item in entries.flatten() {
            let folder = item.path();
            if !folder.is_dir() {
                continue;
            }
            let ws_id = item.file_name().to_string_lossy().to_string();
            if seen_ws.contains(&ws_id) {
                report.skipped_existing += 1;
                continue;
            }
            let proj_path = folder.join("project.json");
            let Ok(raw) = std::fs::read_to_string(&proj_path) else { continue };
            let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else { continue };
            let wp_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("").to_ascii_lowercase();
            if matches!(wp_type.as_str(), "web" | "application" | "scene") {
                report.skipped_unsupported += 1;
                continue;
            }
            let Some(rel_file) = val.get("file").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
                report.skipped_unsupported += 1;
                continue;
            };
            let target = folder.join(rel_file);
            let ext = target.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
            if WallpaperKind::from_ext(&ext).is_none() || !target.is_file() {
                report.skipped_unsupported += 1;
                continue;
            }
            let title = val
                .get("title")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&ws_id)
                .to_string();
            let preview = val
                .get("preview")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|p| folder.join(p))
                .filter(|p| p.is_file())
                .or_else(|| {
                    ["preview.jpg", "preview.png", "preview.gif"]
                        .into_iter()
                        .map(|n| folder.join(n))
                        .find(|p| p.is_file())
                });

            match import_file_with_meta(db, &target, title, preview.as_deref(), Some(ws_id.clone())) {
                Ok(_) => {
                    seen_ws.insert(ws_id);
                    report.imported += 1;
                }
                Err(e) => {
                    report.errors.push(format!("{ws_id}: {e}"));
                }
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_managed_names_against_traversal() {
        assert!(valid_managed_name("wp-12345.mp4"));
        assert!(valid_managed_name("builtin-obsidian-liquid.png"));
        assert!(!valid_managed_name("../evil.mp4"));
        assert!(!valid_managed_name(r"sub\file.mp4"));
        assert!(!valid_managed_name(""));
    }

    #[test]
    fn parses_steam_library_vdf() {
        let sample = r#"
"libraryfolders"
{
    "0"
    {
        "path"      "C:\\Program Files (x86)\\Steam"
    }
    "1"
    {
        "path"      "D:\\Games\\SteamLibrary"
    }
}
"#;
        let parsed = parse_library_folders_vdf(sample);
        assert_eq!(parsed, vec![PathBuf::from(r"C:\Program Files (x86)\Steam"), PathBuf::from(r"D:\Games\SteamLibrary")]);
    }

    #[test]
    fn classifies_supported_extensions() {
        assert_eq!(WallpaperKind::from_ext("MP4"), Some(WallpaperKind::Video));
        assert_eq!(WallpaperKind::from_ext("webm"), Some(WallpaperKind::Video));
        assert_eq!(WallpaperKind::from_ext("wgsl"), Some(WallpaperKind::Shader));
        assert_eq!(WallpaperKind::from_ext("gif"), Some(WallpaperKind::AnimatedImage));
        assert_eq!(WallpaperKind::from_ext("png"), Some(WallpaperKind::StaticImage));
        assert_eq!(WallpaperKind::from_ext("pkg"), None);
        assert_eq!(WallpaperKind::from_ext("html"), None);
    }
}
