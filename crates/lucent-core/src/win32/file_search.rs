//! Files and folders in the search (« holiday » finds `Holiday 2025.mp4`): a name index of the user's own folders
//! (Desktop, Documents, Downloads, Pictures, Videos, Music, their OneDrive copies), built on a background thread at
//! the first search and rebuilt when older than 10 minutes. Names only: no file is opened or read.
//
// shortcut: a walk of the profile folders, not the Windows Search index (no other drives, no file contents);
// switch to `Search.CollatorDSO` over OLE DB if people ask for whole-disk or content search.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;

use super::app_search::fold;

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FileHit {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
}

struct Entry {
    folded: String,
    path: String,
    is_dir: bool,
}

impl Entry {
    fn to_hit(&self) -> FileHit {
        let name = self.path.rsplit(['\\', '/']).next().unwrap_or(&self.path).to_string();
        FileHit { name, path: self.path.clone(), is_dir: self.is_dir }
    }
}

struct Index {
    built: Option<Instant>,
    last_used: Option<Instant>,
    building: bool,
    entries: Vec<Entry>,
}

static INDEX: Mutex<Index> = Mutex::new(Index { built: None, last_used: None, building: false, entries: Vec::new() });

const MAX_ENTRIES: usize = 60_000;
const MAX_DEPTH: usize = 8;
const FRESH: Duration = Duration::from_secs(600);

/// Drop the in-memory file index if it has not been queried for at least `idle`.
pub fn clear_if_idle(idle: Duration) {
    if let Ok(mut i) = INDEX.lock() {
        if !i.entries.is_empty() && !i.building && i.last_used.is_none_or(|t| t.elapsed() >= idle) {
            i.entries = Vec::new();
            i.built = None;
        }
    }
}

fn roots() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from) else { return Vec::new() };
    let mut out = Vec::new();
    for base in [home.clone(), home.join("OneDrive")] {
        for d in ["Desktop", "Documents", "Downloads", "Pictures", "Videos", "Music", "Bureau", "Images", "Vidéos", "Musique"] {
            let p = base.join(d);
            if p.is_dir() && !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// Folders never worth listing: dependencies, build output, VCS and caches.
fn skipped(name: &str) -> bool {
    name.starts_with('.') || matches!(name, "node_modules" | "target" | "__pycache__" | "venv" | ".venv" | "dist" | "build" | "obj" | "bin" | "$RECYCLE.BIN")
}

fn walk(dir: &Path, depth: usize, out: &mut Vec<Entry>) {
    if depth > MAX_DEPTH || out.len() >= MAX_ENTRIES {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        if out.len() >= MAX_ENTRIES {
            return;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(ft) = e.file_type() else { continue };
        // Junctions / symlinks are not followed (loops, other drives).
        if ft.is_symlink() {
            continue;
        }
        let is_dir = ft.is_dir();
        if is_dir && skipped(&name) {
            continue;
        }
        let path = e.path();
        out.push(Entry { folded: fold(&name), path: path.to_string_lossy().into_owned(), is_dir });
        if is_dir {
            walk(&path, depth + 1, out);
        }
    }
}

fn build() {
    let mut entries = Vec::new();
    for r in roots() {
        walk(&r, 0, &mut entries);
    }
    entries.shrink_to_fit();
    if let Ok(mut i) = INDEX.lock() {
        i.entries = entries;
        i.built = Some(Instant::now());
        i.building = false;
    }
    super::request_trim(Duration::from_secs(2));
}

/// Rank: whole name, then name start, then a word start, then anywhere; shorter names first within a rank.
fn rank(name: &str, q: &str) -> Option<(u8, usize)> {
    let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
    let r = if stem == q || name == q {
        0
    } else if name.starts_with(q) {
        1
    } else if name.match_indices(q).any(|(i, _)| i > 0 && !name.as_bytes()[i - 1].is_ascii_alphanumeric()) {
        2
    } else if name.contains(q) {
        3
    } else {
        return None;
    };
    Some((r, name.len()))
}

fn best(entries: &[Entry], q: &str, limit: usize) -> Vec<FileHit> {
    let mut hits: Vec<((u8, usize), &Entry)> = entries.iter().filter_map(|e| rank(&e.folded, q).map(|k| (k, e))).collect();
    hits.sort_by_key(|(k, _)| *k);
    hits.into_iter().take(limit).map(|(_, e)| e.to_hit()).collect()
}

/// The best `limit` files and folders whose name contains the query (3 letters at least). Empty while the first
/// index is still being built.
pub fn search(query: &str, limit: usize) -> Vec<FileHit> {
    let q = fold(query.trim());
    if q.chars().count() < 3 {
        return Vec::new();
    }
    let Ok(mut i) = INDEX.lock() else { return Vec::new() };
    i.last_used = Some(Instant::now());
    if !i.building && i.built.is_none_or(|t| t.elapsed() > FRESH) {
        i.building = true;
        let _ = std::thread::Builder::new().name("lucent-files".into()).spawn(build);
    }
    best(&i.entries, &q, limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(name: &str) -> Entry {
        Entry { folded: fold(name), path: format!(r"C:\{name}"), is_dir: false }
    }

    #[test]
    fn whole_names_and_starts_rank_first() {
        let entries = vec![e("old holiday notes.txt"), e("Holiday 2025.mp4"), e("holiday.png"), e("myholidays.zip"), e("work.docx")];
        let names: Vec<String> = best(&entries, "holiday", 10).into_iter().map(|h| h.name).collect();
        assert_eq!(names, ["holiday.png", "Holiday 2025.mp4", "old holiday notes.txt", "myholidays.zip"]);
        assert!(skipped("node_modules") && skipped(".git") && !skipped("Photos"));
    }
}

#[cfg(test)]
mod live {
    /// `cargo test -p lucent-core --lib live_files -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_files() {
        let t = std::time::Instant::now();
        let _ = super::search("ssstik", 5);
        while super::INDEX.lock().unwrap().built.is_none() {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        println!("built in {:?}, {} entries", t.elapsed(), super::INDEX.lock().unwrap().entries.len());
        for h in super::search("ssstik", 5) {
            println!("{}", h.path);
        }
    }
}
