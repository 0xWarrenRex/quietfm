use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use crate::sha256::Sha256;

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub name: String,
    pub size: u64,
    pub mtime_ms: i64,
}

#[derive(Debug, Clone)]
pub struct DirNode {
    pub rel_path: String,
    pub name: String,
    pub dir_mtime_ms: i64,
    pub direct_hash: String,
    pub tree_hash: String,
    pub direct_files: u64,
    pub direct_dirs: u64,
    pub direct_size: u64,
    pub total_files: u64,
    pub total_dirs: u64,
    pub total_size: u64,
    pub is_mount: bool,
    pub fs_device: String,
    pub fs_type: String,
    pub files: Vec<FileEntry>,
    pub subdirs: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SyncStats {
    pub mode: String,
    pub scope: String,
    pub scanned_dirs: u64,
    pub skipped_dirs: u64,
    pub changed_dirs: u64,
    pub elapsed_ms: u64,
    pub manifest_written: bool,
    pub finished_unix: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct IndexData {
    pub dirs: BTreeMap<String, DirNode>,
    pub last_sync_unix: u64,
    pub loaded_from_manifest: bool,
}

impl Default for IndexData {
    fn default() -> Self {
        Self {
            dirs: BTreeMap::new(),
            last_sync_unix: 0,
            loaded_from_manifest: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub is_dir: bool,
    pub is_mount: bool,
    pub fs_type: String,
    pub rel_path: String,
    pub parent_path: String,
    pub name: String,
    pub size: u64,
    pub mtime_ms: i64,
    pub total_files: u64,
    pub total_dirs: u64,
    pub tree_hash: String,
    pub score: u8,
}

pub struct FileIndex {
    pub root: PathBuf,
    pub root_canonical: PathBuf,
    pub manifest_path: PathBuf,
    pub data: RwLock<IndexData>,
    pub syncing: AtomicBool,
    pub last_stats: Mutex<SyncStats>,
}

impl FileIndex {
    pub fn new(root: PathBuf, manifest_path: PathBuf) -> Result<Arc<Self>, String> {
        let root_canonical = fs::canonicalize(&root)
            .map_err(|e| format!("failed to access root {}: {}", root.display(), e))?;
        let idx = Arc::new(Self {
            root,
            root_canonical,
            manifest_path,
            data: RwLock::new(IndexData::default()),
            syncing: AtomicBool::new(false),
            last_stats: Mutex::new(SyncStats::default()),
        });
        let _ = idx.load_manifest();
        Ok(idx)
    }

    pub fn is_multi_disk_container(&self) -> bool {
        self.root_canonical == Path::new("/mnt")
    }

    pub fn has_data(&self) -> bool {
        self.data.read().map(|d| !d.dirs.is_empty()).unwrap_or(false)
    }

    pub fn lookup_file_meta(&self, rel_path: &str) -> Option<(u64, i64)> {
        let parent = parent_rel(rel_path);
        let name = dir_display_name(rel_path);
        let guard = self.data.read().ok()?;
        let node = guard.dirs.get(&parent)?;
        node.files
            .iter()
            .find(|f| f.name == name)
            .map(|f| (f.size, f.mtime_ms))
    }

    pub fn snapshot_videos(&self) -> (String, Vec<(String, u64, i64)>) {
        let guard = match self.data.read() {
            Ok(g) => g,
            Err(_) => return (String::new(), Vec::new()),
        };
        let root_hash = guard
            .dirs
            .get("")
            .map(|r| r.tree_hash.clone())
            .unwrap_or_default();
        if root_hash.is_empty() {
            return (String::new(), Vec::new());
        }
        let mut videos = Vec::new();
        for (dir_rel, node) in &guard.dirs {
            for f in &node.files {
                if file_kind(&f.name) == "video" {
                    let is_iso = f
                        .name
                        .rsplit('.')
                        .next()
                        .map(|e| e.eq_ignore_ascii_case("iso"))
                        .unwrap_or(false);
                    if is_iso {
                        continue;
                    }
                    let rel = if dir_rel.is_empty() {
                        f.name.clone()
                    } else {
                        format!("{}/{}", dir_rel, f.name)
                    };
                    videos.push((rel, f.size, f.mtime_ms));
                }
            }
        }
        (root_hash, videos)
    }

    pub fn load_manifest(&self) -> Result<bool, String> {
        if !self.manifest_path.exists() {
            return Ok(false);
        }
        let file = File::open(&self.manifest_path).map_err(|e| e.to_string())?;
        let reader = BufReader::with_capacity(64 * 1024, file);
        let mut lines = reader.lines();
        let header = match lines.next() {
            Some(Ok(h)) => h,
            _ => return Ok(false),
        };
        let hparts: Vec<&str> = header.split('\t').collect();
        if hparts.first().copied() != Some("QFM2") {
            return Ok(false);
        }
        let saved_root = hparts.get(3).map(|s| unescape_field(s)).unwrap_or_default();
        if saved_root != self.root_canonical.to_string_lossy() {
            return Ok(false);
        }
        let last_sync_unix: u64 = hparts.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        let mounts = load_linux_mounts(&self.root_canonical);

        let mut dirs: BTreeMap<String, DirNode> = BTreeMap::new();
        for line in lines {
            let line = match line {
                Ok(l) => l,
                Err(_) => continue,
            };
            if line.is_empty() {
                continue;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            match parts[0] {
                "D" if parts.len() >= 11 => {
                    let rel_path = unescape_field(parts[1]);
                    let name = dir_display_name(&rel_path);
                    let (is_mount, fs_device, fs_type) = match mounts.get(&rel_path) {
                        Some((dev, fst)) => (true, dev.clone(), fst.clone()),
                        None => (
                            parts.get(11).map(|s| *s == "1").unwrap_or(false),
                            parts.get(12).map(|s| unescape_field(s)).unwrap_or_default(),
                            parts.get(13).map(|s| unescape_field(s)).unwrap_or_default(),
                        ),
                    };
                    let node = DirNode {
                        rel_path: rel_path.clone(),
                        name,
                        dir_mtime_ms: parts[2].parse().unwrap_or(0),
                        direct_hash: parts[3].to_string(),
                        tree_hash: parts[4].to_string(),
                        direct_files: parts[5].parse().unwrap_or(0),
                        direct_dirs: parts[6].parse().unwrap_or(0),
                        direct_size: parts[7].parse().unwrap_or(0),
                        total_files: parts[8].parse().unwrap_or(0),
                        total_dirs: parts[9].parse().unwrap_or(0),
                        total_size: parts[10].parse().unwrap_or(0),
                        is_mount,
                        fs_device,
                        fs_type,
                        files: Vec::new(),
                        subdirs: Vec::new(),
                    };
                    dirs.insert(rel_path, node);
                }
                "F" if parts.len() >= 5 => {
                    let parent = unescape_field(parts[1]);
                    if let Some(d) = dirs.get_mut(&parent) {
                        d.files.push(FileEntry {
                            name: unescape_field(parts[2]),
                            size: parts[3].parse().unwrap_or(0),
                            mtime_ms: parts[4].parse().unwrap_or(0),
                        });
                    }
                }
                _ => {}
            }
        }

        let keys: Vec<String> = dirs.keys().cloned().collect();
        for k in keys {
            if k.is_empty() {
                continue;
            }
            let parent = parent_rel(&k);
            if let Some(pnode) = dirs.get_mut(&parent) {
                pnode.subdirs.push(k);
            }
        }
        for node in dirs.values_mut() {
            node.subdirs.sort();
            node.files.sort_by(|a, b| a.name.cmp(&b.name));
        }

        if !dirs.contains_key("") {
            return Ok(false);
        }

        if let Ok(mut guard) = self.data.write() {
            guard.dirs = dirs;
            guard.last_sync_unix = last_sync_unix;
            guard.loaded_from_manifest = true;
        }
        Ok(true)
    }

    fn save_manifest_data(&self, data: &IndexData) -> Result<(), String> {
        if let Some(parent) = self.manifest_path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tmp_path = self.manifest_path.with_extension("tsv.tmp");
        let file = File::create(&tmp_path).map_err(|e| e.to_string())?;
        let mut w = BufWriter::with_capacity(64 * 1024, file);
        let root_hash = data
            .dirs
            .get("")
            .map(|d| d.tree_hash.as_str())
            .unwrap_or("");
        writeln!(
            w,
            "QFM2\t{}\t{}\t{}",
            data.last_sync_unix,
            root_hash,
            escape_field(&self.root_canonical.to_string_lossy()),
        )
        .map_err(|e| e.to_string())?;

        for node in data.dirs.values() {
            writeln!(
                w,
                "D\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                escape_field(&node.rel_path),
                node.dir_mtime_ms,
                node.direct_hash,
                node.tree_hash,
                node.direct_files,
                node.direct_dirs,
                node.direct_size,
                node.total_files,
                node.total_dirs,
                node.total_size,
                if node.is_mount { 1 } else { 0 },
                escape_field(&node.fs_device),
                escape_field(&node.fs_type),
            )
            .map_err(|e| e.to_string())?;
        }
        for node in data.dirs.values() {
            let parent_enc = escape_field(&node.rel_path);
            for f in &node.files {
                writeln!(
                    w,
                    "F\t{}\t{}\t{}\t{}",
                    parent_enc,
                    escape_field(&f.name),
                    f.size,
                    f.mtime_ms,
                )
                .map_err(|e| e.to_string())?;
            }
        }
        w.flush().map_err(|e| e.to_string())?;
        if let Ok(inner) = w.into_inner() {
            let _ = inner.sync_all();
        }
        fs::rename(&tmp_path, &self.manifest_path).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn sync_incremental(&self, deep: bool, scope_rel: &str) -> Result<SyncStats, String> {
        let scope = sanitize_rel_path(scope_rel)?;
        if self
            .syncing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("sync already in progress".to_string());
        }

        let start = Instant::now();
        let result = self.run_sync_inner(deep, &scope, start);
        self.syncing.store(false, Ordering::SeqCst);
        result
    }

    fn run_sync_inner(
        &self,
        deep: bool,
        scope: &str,
        start: Instant,
    ) -> Result<SyncStats, String> {
        let old_dirs = self
            .data
            .read()
            .map(|d| d.dirs.clone())
            .unwrap_or_default();
        let old_root_hash = old_dirs
            .get("")
            .map(|d| d.tree_hash.clone())
            .unwrap_or_default();

        let mounts = load_linux_mounts(&self.root_canonical);
        let mut stats = SyncStats {
            mode: if deep { "deep" } else { "fast" }.to_string(),
            scope: scope.to_string(),
            ..Default::default()
        };

        let mut new_dirs = if scope.is_empty() || !old_dirs.contains_key("") {
            BTreeMap::new()
        } else {
            let prefix = format!("{}/", scope);
            let mut cloned = BTreeMap::new();
            for (k, v) in &old_dirs {
                if k != scope && !k.starts_with(&prefix) {
                    cloned.insert(k.clone(), v.clone());
                }
            }
            cloned
        };

        let walk_root = if scope.is_empty() || !old_dirs.contains_key("") {
            ""
        } else {
            scope
        };

        let parent_dev = if walk_root.is_empty() {
            None
        } else {
            let p_abs = join_rel(&self.root_canonical, &parent_rel(walk_root));
            fs::symlink_metadata(&p_abs).ok().and_then(|m| meta_dev(&m))
        };

        self.walk_dir(
            walk_root,
            parent_dev,
            deep,
            &mounts,
            &old_dirs,
            &mut new_dirs,
            &mut stats,
        )?;

        if !walk_root.is_empty() {
            recompute_ancestors(walk_root, &mut new_dirs, &mut stats);
        }

        let new_root_hash = new_dirs
            .get("")
            .map(|d| d.tree_hash.clone())
            .unwrap_or_default();
        let changed = new_root_hash != old_root_hash || !self.manifest_path.exists();
        let now = unix_now();
        stats.elapsed_ms = start.elapsed().as_millis() as u64;
        stats.finished_unix = now;
        stats.manifest_written = changed;

        let snapshot_to_save = {
            let mut guard = self.data.write().map_err(|_| "lock poisoned".to_string())?;
            guard.dirs = new_dirs;
            guard.last_sync_unix = now;
            if changed {
                Some(guard.clone())
            } else {
                None
            }
        };

        if let Some(snap) = snapshot_to_save {
            if let Err(e) = self.save_manifest_data(&snap) {
                stats.error = Some(e);
            }
        }

        if let Ok(mut st) = self.last_stats.lock() {
            *st = stats.clone();
        }
        Ok(stats)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_dir(
        &self,
        rel: &str,
        parent_dev: Option<u64>,
        deep: bool,
        mounts: &HashMap<String, (String, String)>,
        old_dirs: &BTreeMap<String, DirNode>,
        out_dirs: &mut BTreeMap<String, DirNode>,
        stats: &mut SyncStats,
    ) -> Result<(String, u64, u64, u64), String> {
        let abs = join_rel(&self.root_canonical, rel);
        let dir_meta = fs::symlink_metadata(&abs)
            .map_err(|e| format!("stat dir {}: {}", rel, e))?;
        let cur_dir_mtime_ms = meta_mtime_ms(&dir_meta);
        let cur_dev = meta_dev(&dir_meta);

        let (is_mount, fs_device, fs_type) = if !rel.is_empty() {
            if let Some((dev, fst)) = mounts.get(rel) {
                (true, dev.clone(), fst.clone())
            } else if parent_dev.is_some() && cur_dev.is_some() && parent_dev != cur_dev {
                (true, String::new(), String::new())
            } else {
                (false, String::new(), String::new())
            }
        } else {
            (false, String::new(), String::new())
        };

        let old_opt = old_dirs.get(rel);
        // For multi-disk container `/mnt` itself (in-RAM tmpfs), always list its top-level entries (<0.01ms, 0 HDD I/O)
        // so newly attached/mounted disks are always discovered immediately while unchanged disks are skipped.
        let force_scan_top = rel.is_empty() && self.is_multi_disk_container();
        let can_skip_direct = !deep
            && !force_scan_top
            && old_opt
                .map(|o| o.dir_mtime_ms == cur_dir_mtime_ms && o.is_mount == is_mount)
                .unwrap_or(false);

        let (files, subdir_rels, direct_hash, direct_files, direct_dirs, direct_size, direct_changed) =
            if can_skip_direct {
                let o = old_opt.unwrap();
                stats.skipped_dirs += 1;
                (
                    o.files.clone(),
                    o.subdirs.clone(),
                    o.direct_hash.clone(),
                    o.direct_files,
                    o.direct_dirs,
                    o.direct_size,
                    false,
                )
            } else {
                stats.scanned_dirs += 1;
                let (files, subdir_rels, direct_hash, direct_size) =
                    scan_dir_direct(&abs, rel)?;
                let direct_files = files.len() as u64;
                let direct_dirs = subdir_rels.len() as u64;
                let direct_changed = old_opt
                    .map(|o| o.direct_hash != direct_hash || o.is_mount != is_mount)
                    .unwrap_or(true);
                (
                    files,
                    subdir_rels,
                    direct_hash,
                    direct_files,
                    direct_dirs,
                    direct_size,
                    direct_changed,
                )
            };

        let mut total_files = direct_files;
        let mut total_dirs = 0u64;
        let mut total_size = direct_size;
        let mut valid_subdirs = Vec::with_capacity(subdir_rels.len());
        let mut child_hashes: Vec<(String, String)> = Vec::with_capacity(subdir_rels.len());

        for child_rel in subdir_rels {
            match self.walk_dir(&child_rel, cur_dev, deep, mounts, old_dirs, out_dirs, stats) {
                Ok((ch_hash, ch_files, ch_dirs, ch_size)) => {
                    let ch_name = dir_display_name(&child_rel);
                    child_hashes.push((ch_name, ch_hash));
                    total_files += ch_files;
                    total_dirs += 1 + ch_dirs;
                    total_size += ch_size;
                    valid_subdirs.push(child_rel);
                }
                Err(_) => {}
            }
        }

        let (final_direct_hash, final_direct_dirs) = if valid_subdirs.len() as u64 != direct_dirs {
            let dh = compute_direct_hash(&files, &valid_subdirs);
            (dh, valid_subdirs.len() as u64)
        } else {
            (direct_hash, direct_dirs)
        };

        let tree_hash = compute_tree_hash(&final_direct_hash, &child_hashes);
        let tree_changed = old_opt
            .map(|o| o.tree_hash != tree_hash)
            .unwrap_or(true);

        if direct_changed || tree_changed {
            stats.changed_dirs += 1;
        }

        let (final_total_files, final_total_dirs, final_total_size) = if !tree_changed {
            let o = old_opt.unwrap();
            (o.total_files, o.total_dirs, o.total_size)
        } else {
            (total_files, total_dirs, total_size)
        };

        let node = DirNode {
            rel_path: rel.to_string(),
            name: dir_display_name(rel),
            dir_mtime_ms: cur_dir_mtime_ms,
            direct_hash: final_direct_hash,
            tree_hash: tree_hash.clone(),
            direct_files,
            direct_dirs: final_direct_dirs,
            direct_size,
            total_files: final_total_files,
            total_dirs: final_total_dirs,
            total_size: final_total_size,
            is_mount,
            fs_device,
            fs_type,
            files,
            subdirs: valid_subdirs,
        };
        out_dirs.insert(rel.to_string(), node);

        Ok((tree_hash, final_total_files, final_total_dirs, final_total_size))
    }

    pub fn is_protected_mount(&self, rel: &str, abs: &Path) -> bool {
        if rel.is_empty() {
            return true;
        }
        // Protect any top-level entry directly inside `/mnt` container as well as any real mountpoint.
        if self.is_multi_disk_container() && !rel.contains('/') {
            return true;
        }
        let mounts = load_linux_mounts(&self.root_canonical);
        if mounts.contains_key(rel) {
            return true;
        }
        if let (Ok(m), Some(p)) = (fs::symlink_metadata(abs), abs.parent()) {
            if let Ok(pm) = fs::symlink_metadata(p) {
                if let (Some(d1), Some(d2)) = (meta_dev(&m), meta_dev(&pm)) {
                    if d1 != d2 {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub fn refresh_paths_after_mutation(&self, rel_dirs: &[String]) {
        let mut unique: Vec<String> = Vec::new();
        for p in rel_dirs {
            if let Ok(clean) = sanitize_rel_path(p) {
                if !unique.contains(&clean) {
                    unique.push(clean);
                }
            }
        }
        for scope in unique {
            let _ = self.sync_incremental(false, &scope);
        }
    }

    pub fn search(
        &self,
        query: &str,
        kind: &str,
        scope_rel: &str,
        limit: usize,
    ) -> Result<Vec<SearchHit>, String> {
        let scope = sanitize_rel_path(scope_rel)?;
        let scope_prefix = if scope.is_empty() {
            String::new()
        } else {
            format!("{}/", scope)
        };
        let tokens: Vec<String> = query
            .split_whitespace()
            .map(|t| t.to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        if tokens.is_empty() && kind == "all" {
            return Ok(Vec::new());
        }

        let guard = self.data.read().map_err(|_| "lock poisoned".to_string())?;
        let mut hits: Vec<SearchHit> = Vec::new();

        for (dir_rel, node) in &guard.dirs {
            let in_scope = scope.is_empty()
                || dir_rel == &scope
                || dir_rel.starts_with(&scope_prefix);
            if !in_scope {
                continue;
            }

            if !dir_rel.is_empty() && (kind == "all" || kind == "dir") {
                let name_lc = node.name.to_lowercase();
                let path_lc = dir_rel.to_lowercase();
                if matches_tokens(&name_lc, &path_lc, &tokens) {
                    let score = compute_match_score(&name_lc, &tokens);
                    hits.push(SearchHit {
                        is_dir: true,
                        is_mount: node.is_mount,
                        fs_type: node.fs_type.clone(),
                        rel_path: dir_rel.clone(),
                        parent_path: parent_rel(dir_rel),
                        name: node.name.clone(),
                        size: node.total_size,
                        mtime_ms: node.dir_mtime_ms,
                        total_files: node.total_files,
                        total_dirs: node.total_dirs,
                        tree_hash: node.tree_hash.clone(),
                        score,
                    });
                }
            }

            if kind != "dir" {
                for f in &node.files {
                    if kind != "all" && kind != "file" && file_kind(&f.name) != kind {
                        continue;
                    }
                    let name_lc = f.name.to_lowercase();
                    let full_rel = if dir_rel.is_empty() {
                        f.name.clone()
                    } else {
                        format!("{}/{}", dir_rel, f.name)
                    };
                    let path_lc = full_rel.to_lowercase();
                    if matches_tokens(&name_lc, &path_lc, &tokens) {
                        let score = compute_match_score(&name_lc, &tokens);
                        hits.push(SearchHit {
                            is_dir: false,
                            is_mount: false,
                            fs_type: String::new(),
                            rel_path: full_rel,
                            parent_path: dir_rel.clone(),
                            name: f.name.clone(),
                            size: f.size,
                            mtime_ms: f.mtime_ms,
                            total_files: 0,
                            total_dirs: 0,
                            tree_hash: String::new(),
                            score,
                        });
                    }
                }
            }
        }

        hits.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| b.is_dir.cmp(&a.is_dir))
                .then_with(|| b.size.cmp(&a.size))
                .then_with(|| a.name.cmp(&b.name))
        });
        if hits.len() > limit {
            hits.truncate(limit);
        }
        Ok(hits)
    }

    pub fn resolve_existing_safe(&self, rel: &str) -> Result<(String, PathBuf), String> {
        let clean = sanitize_rel_path(rel)?;
        let candidate = join_rel(&self.root_canonical, &clean);
        let canon = fs::canonicalize(&candidate)
            .map_err(|_| "path not found".to_string())?;
        if !canon.starts_with(&self.root_canonical) {
            return Err("access denied: path escapes root".to_string());
        }
        Ok((clean, canon))
    }

    pub fn resolve_new_child_safe(
        &self,
        parent_rel: &str,
        name: &str,
    ) -> Result<(String, PathBuf), String> {
        validate_single_name(name)?;
        let (clean_parent, parent_abs) = self.resolve_existing_safe(parent_rel)?;
        if !parent_abs.is_dir() {
            return Err("parent is not a directory".to_string());
        }
        let target_abs = parent_abs.join(name);
        let target_rel = if clean_parent.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", clean_parent, name)
        };
        Ok((target_rel, target_abs))
    }
}

/// Move file or directory, transparently handling cross-filesystem (EXDEV) moves across different hard drives.
pub fn move_path_any_fs(src: &Path, dst: &Path) -> Result<(), String> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(18) => {
            copy_recursive(src, dst)?;
            if src.is_dir() {
                fs::remove_dir_all(src).map_err(|err| format!("cleanup after cross-disk move failed: {}", err))?;
            } else {
                fs::remove_file(src).map_err(|err| format!("cleanup after cross-disk move failed: {}", err))?;
            }
            Ok(())
        }
        Err(e) => Err(format!("move failed: {}", e)),
    }
}

fn copy_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(src).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_dir() {
        fs::create_dir_all(dst).map_err(|e| e.to_string())?;
        for entry in fs::read_dir(src).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            copy_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else if meta.is_file() {
        fs::copy(src, dst).map_err(|e| format!("copy failed: {}", e))?;
    }
    Ok(())
}

fn load_linux_mounts(root_canonical: &Path) -> HashMap<String, (String, String)> {
    let mut map = HashMap::new();
    let content = match fs::read_to_string("/proc/mounts") {
        Ok(c) => c,
        Err(_) => return map,
    };
    let root_str = root_canonical.to_string_lossy();
    let prefix = if root_str == "/" {
        "/".to_string()
    } else {
        format!("{}/", root_str.trim_end_matches('/'))
    };

    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let dev = match parts.next() {
            Some(d) => d,
            None => continue,
        };
        let mnt = match parts.next() {
            Some(m) => decode_mount_octal(m),
            None => continue,
        };
        let fstype = parts.next().unwrap_or("");
        if let Some(rest) = mnt.strip_prefix(&prefix) {
            if !rest.is_empty() {
                map.insert(rest.to_string(), (dev.to_string(), fstype.to_string()));
            }
        }
    }
    map
}

fn decode_mount_octal(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            if let Ok(oct) = std::str::from_utf8(&bytes[i + 1..i + 4]) {
                if let Ok(v) = u8::from_str_radix(oct, 8) {
                    out.push(v);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn recompute_ancestors(
    start_rel: &str,
    dirs: &mut BTreeMap<String, DirNode>,
    stats: &mut SyncStats,
) {
    let mut cur = start_rel.to_string();
    loop {
        if cur.is_empty() {
            break;
        }
        let parent = parent_rel(&cur);
        if let Some(pnode) = dirs.get(&parent).cloned() {
            let mut total_files = pnode.direct_files;
            let mut total_dirs = 0u64;
            let mut total_size = pnode.direct_size;
            let mut child_hashes: Vec<(String, String)> = Vec::new();
            let mut kept_subdirs: Vec<String> = Vec::new();

            for sub in &pnode.subdirs {
                if let Some(cnode) = dirs.get(sub) {
                    child_hashes.push((cnode.name.clone(), cnode.tree_hash.clone()));
                    total_files += cnode.total_files;
                    total_dirs += 1 + cnode.total_dirs;
                    total_size += cnode.total_size;
                    kept_subdirs.push(sub.clone());
                }
            }
            if dirs.contains_key(&cur) && !kept_subdirs.contains(&cur) {
                if let Some(cnode) = dirs.get(&cur) {
                    child_hashes.push((cnode.name.clone(), cnode.tree_hash.clone()));
                    total_files += cnode.total_files;
                    total_dirs += 1 + cnode.total_dirs;
                    total_size += cnode.total_size;
                    kept_subdirs.push(cur.clone());
                }
                kept_subdirs.sort();
                child_hashes.sort_by(|a, b| a.0.cmp(&b.0));
            }

            let new_tree_hash = compute_tree_hash(&pnode.direct_hash, &child_hashes);
            if new_tree_hash != pnode.tree_hash {
                stats.changed_dirs += 1;
            }
            if let Some(pmut) = dirs.get_mut(&parent) {
                pmut.subdirs = kept_subdirs;
                pmut.direct_dirs = pmut.subdirs.len() as u64;
                pmut.tree_hash = new_tree_hash;
                pmut.total_files = total_files;
                pmut.total_dirs = total_dirs;
                pmut.total_size = total_size;
            }
        }
        cur = parent;
    }
}

fn scan_dir_direct(
    abs_dir: &Path,
    rel: &str,
) -> Result<(Vec<FileEntry>, Vec<String>, String, u64), String> {
    let rd = fs::read_dir(abs_dir).map_err(|e| format!("readdir {}: {}", rel, e))?;
    let mut files: Vec<FileEntry> = Vec::new();
    let mut subdirs: Vec<String> = Vec::new();
    let mut direct_size: u64 = 0;

    for entry in rd.flatten() {
        let fname = entry.file_name();
        let name = fname.to_string_lossy().into_owned();
        let meta = match fs::symlink_metadata(entry.path()) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            let child_rel = if rel.is_empty() {
                name
            } else {
                format!("{}/{}", rel, name)
            };
            subdirs.push(child_rel);
        } else if ft.is_file() {
            let sz = meta.len();
            direct_size = direct_size.saturating_add(sz);
            files.push(FileEntry {
                name,
                size: sz,
                mtime_ms: meta_mtime_ms(&meta),
            });
        }
    }

    files.sort_by(|a, b| a.name.cmp(&b.name));
    subdirs.sort();
    let direct_hash = compute_direct_hash(&files, &subdirs);
    Ok((files, subdirs, direct_hash, direct_size))
}

fn compute_direct_hash(files: &[FileEntry], subdirs: &[String]) -> String {
    let mut h = Sha256::new();
    h.update(b"DIRECT_V1\0");
    for f in files {
        h.update(b"F\0");
        h.update(f.name.as_bytes());
        h.update(b"\0");
        h.update(&f.size.to_le_bytes());
        h.update(&f.mtime_ms.to_le_bytes());
    }
    for d in subdirs {
        h.update(b"D\0");
        h.update(dir_display_name(d).as_bytes());
        h.update(b"\0");
    }
    let hex = h.finalize_hex();
    hex[..32].to_string()
}

fn compute_tree_hash(direct_hash: &str, child_hashes: &[(String, String)]) -> String {
    let mut h = Sha256::new();
    h.update(b"TREE_V1\0");
    h.update(direct_hash.as_bytes());
    for (name, ch) in child_hashes {
        h.update(b"\0");
        h.update(name.as_bytes());
        h.update(b"=");
        h.update(ch.as_bytes());
    }
    let hex = h.finalize_hex();
    hex[..32].to_string()
}

fn matches_tokens(name_lc: &str, path_lc: &str, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    tokens
        .iter()
        .all(|t| name_lc.contains(t.as_str()) || path_lc.contains(t.as_str()))
}

fn compute_match_score(name_lc: &str, tokens: &[String]) -> u8 {
    if tokens.is_empty() {
        return 1;
    }
    if tokens.len() == 1 && name_lc == tokens[0] {
        return 4;
    }
    if name_lc.starts_with(tokens[0].as_str()) {
        return 3;
    }
    if tokens.iter().all(|t| name_lc.contains(t.as_str())) {
        return 2;
    }
    1
}

pub fn file_kind(name: &str) -> &'static str {
    let ext = name
        .rsplit('.')
        .next()
        .filter(|_| name.contains('.'))
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "mkv" | "avi" | "wmv" | "mov" | "webm" | "flv" | "f4v" | "m4v" | "ts"
        | "m2ts" | "mts" | "mpg" | "mpeg" | "vob" | "rmvb" | "rm" | "3gp" | "ogv" | "iso"
        | "hevc" | "h265" | "265" | "h264" | "264" => "video",
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "heic" | "heif" | "avif"
        | "ico" => "image",
        "mp3" | "flac" | "wav" | "aac" | "m4a" | "ogg" | "opus" | "wma" => "audio",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "csv"
        | "json" | "xml" | "log" | "conf" | "ini" | "yaml" | "yml" | "toml" => "doc",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "zst" => "archive",
        _ => "other",
    }
}

pub fn sanitize_rel_path(raw: &str) -> Result<String, String> {
    if raw.contains('\0') {
        return Err("invalid null byte in path".to_string());
    }
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err("path traversal not allowed".to_string());
        }
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

pub fn validate_single_name(name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err("invalid file or folder name".to_string());
    }
    let p = Path::new(trimmed);
    let mut comps = p.components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err("invalid name".to_string()),
    }
}

pub fn parent_rel(rel: &str) -> String {
    match rel.rfind('/') {
        Some(idx) => rel[..idx].to_string(),
        None => String::new(),
    }
}

pub fn dir_display_name(rel: &str) -> String {
    if rel.is_empty() {
        return "/".to_string();
    }
    match rel.rfind('/') {
        Some(idx) => rel[idx + 1..].to_string(),
        None => rel.to_string(),
    }
}

pub fn join_rel(root: &Path, rel: &str) -> PathBuf {
    if rel.is_empty() {
        root.to_path_buf()
    } else {
        let mut p = root.to_path_buf();
        for seg in rel.split('/') {
            if !seg.is_empty() {
                p.push(seg);
            }
        }
        p
    }
}

fn meta_mtime_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn meta_dev(meta: &fs::Metadata) -> Option<u64> {
    Some(meta.dev())
}

#[cfg(not(unix))]
fn meta_dev(_meta: &fs::Metadata) -> Option<u64> {
    None
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn escape_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '\t' => out.push_str("%09"),
            '\n' => out.push_str("%0A"),
            '\r' => out.push_str("%0D"),
            c => out.push(c),
        }
    }
    out
}

fn unescape_field(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_merkle_incremental_skip_and_update() {
        let base = std::env::temp_dir().join(format!("quietfm_test_{}", unix_now()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("a/sub1")).unwrap();
        fs::create_dir_all(base.join("b")).unwrap();
        fs::write(base.join("a/sub1/f1.txt"), b"hello").unwrap();
        fs::write(base.join("b/f2.mp4"), b"0123456789").unwrap();
        let manifest = base.join("_manifest.tsv");

        let idx = FileIndex::new(base.join("a"), manifest.clone()).unwrap();
        let s1 = idx.sync_incremental(false, "").unwrap();
        assert_eq!(s1.skipped_dirs, 0);
        assert!(s1.manifest_written);
        {
            let d = idx.data.read().unwrap();
            let root = d.dirs.get("").unwrap();
            assert_eq!(root.total_files, 1);
            assert_eq!(root.total_dirs, 1);
            assert_eq!(root.total_size, 5);
        }

        let s2 = idx.sync_incremental(false, "").unwrap();
        assert_eq!(s2.scanned_dirs, 0);
        assert_eq!(s2.skipped_dirs, 2);
        assert!(!s2.manifest_written);

        let idx2 = FileIndex::new(base.join("a"), manifest.clone()).unwrap();
        assert!(idx2.has_data());
        let hits = idx2.search("f1", "all", "", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].size, 5);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_path_traversal_blocked() {
        assert!(sanitize_rel_path("../etc/passwd").is_err());
        assert!(sanitize_rel_path("a/../../b").is_err());
        assert!(validate_single_name("..").is_err());
        assert!(validate_single_name("a/b").is_err());
        assert_eq!(sanitize_rel_path("/foo/bar/").unwrap(), "foo/bar");
    }
}
