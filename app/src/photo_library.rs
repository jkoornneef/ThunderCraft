use crate::cache_db::{file_hash_hex, norm_key, LibraryObservation, LibraryRoot, PhotoCache};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

/// Number of photos handled by the scan that is running now. The
/// duplicate window reads it to show a live "N scanned" count.
static SCAN_PROGRESS: AtomicUsize = AtomicUsize::new(0);

pub fn scan_progress() -> usize {
    SCAN_PROGRESS.load(Ordering::Relaxed)
}

#[derive(Clone, Debug, Default)]
pub struct ScanScope {
    pub roots: Vec<PathBuf>,
    #[allow(dead_code)]
    pub protected_folders: Vec<PathBuf>,
}

impl ScanScope {
    pub fn new(roots: Vec<PathBuf>, protected_folders: Vec<PathBuf>) -> Result<Self, String> {
        if roots.is_empty() {
            return Err("scan needs at least one folder root".to_string());
        }
        validate_roots(&roots)?;
        Ok(Self { roots, protected_folders })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScanItemKind {
    Photo,
    Sidecar,
}

impl ScanItemKind {
    pub fn database_name(self) -> &'static str {
        match self {
            Self::Photo => "photo",
            Self::Sidecar => "sidecar",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileFingerprint {
    pub kind: ScanItemKind,
    pub file_hash: String,
    pub file_size: i64,
    pub modified_nanos: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanItem {
    pub path: PathBuf,
    pub root_path: PathBuf,
    pub root_key: String,
    pub relative_path: String,
    pub kind: ScanItemKind,
    pub file_hash: String,
    pub file_size: i64,
    pub modified_nanos: i64,
}

impl ScanItem {
    pub fn observation(&self, snapshot_id: i64) -> LibraryObservation {
        LibraryObservation {
            snapshot_id,
            root_key: self.root_key.clone(),
            relative_path: self.relative_path.clone(),
            kind: self.kind.database_name().to_string(),
            file_hash: self.file_hash.clone(),
            file_size: self.file_size,
            modified_nanos: self.modified_nanos,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanIssue {
    pub path: PathBuf,
    pub message: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanResult {
    pub items: Vec<ScanItem>,
    pub issues: Vec<ScanIssue>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ResolvedRoot {
    Confirmed,
    Mismatched,
    Ambiguous,
    Unavailable,
}

pub fn validate_roots(roots: &[PathBuf]) -> Result<(), String> {
    let mut keys: Vec<String> = Vec::new();
    for root in roots {
        if root.as_os_str().is_empty() {
            return Err("a scan root is empty".to_string());
        }
        if !root.is_dir() {
            return Err(format!("scan root is unavailable or not a folder: {}", root.display()));
        }
        let key = norm_key(&root.display().to_string());
        if key.is_empty() {
            return Err("a scan root has no normalized path".to_string());
        }
        keys.push(key);
    }
    for (i, branch) in keys.iter().enumerate() {
        for (j, other) in keys.iter().enumerate().skip(i + 1) {
            let same_or_under = *branch == *other
                || other.starts_with(&format!("{branch}\\"))
                || branch.starts_with(&format!("{other}\\"));
            if same_or_under {
                return Err(format!(
                    "overlapping scan roots are not allowed: {} and {}",
                    roots[i].display(),
                    roots[j].display()
                ));
            }
        }
    }
    Ok(())
}

pub fn is_path_link(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
}

fn walk_photos(
    root: &Path,
    dir: &Path,
    photos: &mut Vec<PathBuf>,
    issues: &mut Vec<ScanIssue>,
) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            issues.push(ScanIssue {
                path: dir.to_path_buf(),
                message: format!("cannot read folder: {error}"),
            });
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                issues.push(ScanIssue { path: dir.to_path_buf(), message: format!("cannot read folder entry: {error}") });
                continue;
            }
        };
        let path = entry.path();
        if path.file_name().and_then(|n| n.to_str()) == Some(".thundercraft-quarantine") { continue; }
        if is_path_link(&path) {
            issues.push(ScanIssue {
                path: path.clone(),
                message: "skipped symbolic link or junction".to_string(),
            });
            continue;
        }
        if path.is_dir() {
            if crate::is_image(&path) {
                issues.push(ScanIssue { path: path.clone(), message: "folder conflicts with a photo path".to_string() });
            }
            walk_photos(root, &path, photos, issues);
        } else if crate::is_image(&path) {
            photos.push(path);
        }
    }
}

fn stamp(path: &Path) -> Option<(i64, i64)> {
    let metadata = fs::metadata(path).ok()?;
    let nanos = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    Some((nanos, metadata.len().min(i64::MAX as u64) as i64))
}

pub fn verified_hash(path: &Path, cache: Option<&PhotoCache>) -> Option<String> {
    if let Some(cache) = cache {
        if let Some(cached) = cache.get(path) {
            if cached.is_fresh_for(path) && cached.file_hash.len() == 64 {
                return Some(cached.file_hash.clone());
            }
        }
    }
    file_hash_hex(path)
}

pub fn fingerprint_file(
    path: &Path,
    kind: ScanItemKind,
    cache: Option<&PhotoCache>,
) -> Option<FileFingerprint> {
    let file_hash = match kind {
        ScanItemKind::Photo => verified_hash(path, cache),
        ScanItemKind::Sidecar => file_hash_hex(path),
    }?;
    let (modified_nanos, file_size) = stamp(path)?;
    Some(FileFingerprint {
        kind,
        file_hash,
        file_size,
        modified_nanos,
    })
}

fn relative_path(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let mut parts: Vec<String> = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(value) => parts.push(value.to_string_lossy().to_string()),
            Component::RootDir | Component::Prefix(_) => {}
            Component::CurDir => {}
            Component::ParentDir => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\\").to_lowercase())
    }
}

pub fn scan_roots(
    scope: &ScanScope,
    cache: Option<&PhotoCache>,
) -> Result<ScanResult, String> {
    validate_roots(&scope.roots)?;
    SCAN_PROGRESS.store(0, Ordering::Relaxed);
    let mut items: Vec<ScanItem> = Vec::new();
    let mut issues: Vec<ScanIssue> = Vec::new();
    let mut seen: HashSet<(String, String, ScanItemKind)> = HashSet::new();

    for root in &scope.roots {
        let root_key = norm_key(&root.display().to_string());
        let mut photos: Vec<PathBuf> = Vec::new();
        walk_photos(root, root, &mut photos, &mut issues);
        photos.sort_by(|a, b| a.display().to_string().to_lowercase().cmp(&b.display().to_string().to_lowercase()));

        for photo in photos {
            SCAN_PROGRESS.fetch_add(1, Ordering::Relaxed);
            let Some(relative) = relative_path(root, &photo) else {
                issues.push(ScanIssue {
                    path: photo.clone(),
                    message: "photo is outside its scan root".to_string(),
                });
                continue;
            };
            if let Some(fingerprint) = fingerprint_file(&photo, ScanItemKind::Photo, cache) {
                let identity = (root_key.clone(), relative.clone(), ScanItemKind::Photo);
                if seen.insert(identity) {
                    items.push(ScanItem {
                        path: photo.clone(),
                        root_path: root.clone(),
                        root_key: root_key.clone(),
                        relative_path: relative,
                        kind: ScanItemKind::Photo,
                        file_hash: fingerprint.file_hash,
                        file_size: fingerprint.file_size,
                        modified_nanos: fingerprint.modified_nanos,
                    });
                }
            } else {
                issues.push(ScanIssue {
                    path: photo.clone(),
                    message: "cannot read photo or calculate SHA-256".to_string(),
                });
            }

            for sidecar in crate::descriptions::existing_sidecars(&photo) {
                let Some(side_relative) = relative_path(root, &sidecar) else {
                    issues.push(ScanIssue {
                        path: sidecar.clone(),
                        message: "sidecar is outside its scan root".to_string(),
                    });
                    continue;
                };
                if let Some(fingerprint) = fingerprint_file(&sidecar, ScanItemKind::Sidecar, None) {
                    let identity = (root_key.clone(), side_relative.clone(), ScanItemKind::Sidecar);
                    if seen.insert(identity) {
                        items.push(ScanItem {
                            path: sidecar.clone(),
                            root_path: root.clone(),
                            root_key: root_key.clone(),
                            relative_path: side_relative,
                            kind: ScanItemKind::Sidecar,
                            file_hash: fingerprint.file_hash,
                            file_size: fingerprint.file_size,
                            modified_nanos: fingerprint.modified_nanos,
                        });
                    }
                } else {
                    issues.push(ScanIssue {
                        path: sidecar.clone(),
                        message: "cannot read sidecar or calculate SHA-256".to_string(),
                    });
                }
            }
        }
    }
    items.sort_by(|a, b| {
        (&a.root_key, &a.relative_path, a.kind.database_name())
            .cmp(&(&b.root_key, &b.relative_path, b.kind.database_name()))
    });
    Ok(ScanResult { items, issues })
}

/// Duplicate scan with a cache fast path (two stages).
///
/// Stage 1 is an index-backed SQL query. It asks the database for
/// the hashes that occur at least twice under each root folder,
/// with their cached (size, modified time) rows.
///
/// Stage 2 walks the folders on disk (this also proves each file
/// still exists). A file whose cached row is a candidate and whose
/// stamp still matches is hashed to confirm the cached hash. A file
/// with no cache row, a stale stamp, or an old short hash is hashed
/// normally. A fresh cached file with a unique hash is not read,
/// unless a hash computed on disk equals its cached hash. Then the
/// cache is consulted for that hash and the file is verified. Rows
/// for deleted files never reach stage 2, so they drop out.
///
/// Falls back to `scan_roots` (full hash of every file) when no root
/// has any cached rows.
pub fn scan_roots_for_duplicates(
    scope: &ScanScope,
    cache: Option<&PhotoCache>,
) -> Result<ScanResult, String> {
    let Some(cache) = cache else {
        return scan_roots(scope, None);
    };
    validate_roots(&scope.roots)?;

    // Candidate map: normalised path -> (cached hash, cached modified_nanos, cached file_size).
    let mut candidates: HashMap<String, (String, i64, i64)> = HashMap::new();
    let mut warm = false;
    for root in &scope.roots {
        let (total, rows) = cache.duplicate_candidates_under(root);
        if total > 0 {
            warm = true;
        }
        for (path, hash, nanos, size) in rows {
            candidates.insert(norm_key(&path), (hash, nanos, size));
        }
    }
    if !warm {
        return scan_roots(scope, Some(cache));
    }

    SCAN_PROGRESS.store(0, Ordering::Relaxed);
    let mut items: Vec<ScanItem> = Vec::new();
    let mut issues: Vec<ScanIssue> = Vec::new();
    let mut seen: HashSet<(String, String, ScanItemKind)> = HashSet::new();

    for root in &scope.roots {
        let root_key = norm_key(&root.display().to_string());
        let mut photos: Vec<PathBuf> = Vec::new();
        walk_photos(root, root, &mut photos, &mut issues);
        photos.sort_by(|a, b| a.display().to_string().to_lowercase().cmp(&b.display().to_string().to_lowercase()));

        // (path, relative, expected hash when verifying a cached candidate)
        let mut to_hash: Vec<(PathBuf, String, Option<String>)> = Vec::new();
        // Fresh cached rows with a unique hash: (path, relative, hash).
        // These are hashed only if that hash turns up on disk.
        let mut deferred_unique: Vec<(PathBuf, String, String)> = Vec::new();

        for photo in photos {
            SCAN_PROGRESS.fetch_add(1, Ordering::Relaxed);
            let Some(relative) = relative_path(root, &photo) else {
                issues.push(ScanIssue {
                    path: photo.clone(),
                    message: "photo is outside its scan root".to_string(),
                });
                continue;
            };
            let disk_stamp = stamp(&photo);
            let cached = cache.get(&photo);
            let cached_ok = cached.as_ref().filter(|c| c.file_hash.len() == 64);
            match (cached_ok, disk_stamp) {
                (Some(c), Some((nanos, size))) if c.modified_nanos == nanos && c.file_size == size => {
                    let key = norm_key(&photo.display().to_string());
                    match candidates.get(&key) {
                        Some((cand_hash, cand_nanos, cand_size))
                            if *cand_nanos == nanos && *cand_size == size && *cand_hash == c.file_hash =>
                        {
                            to_hash.push((photo.clone(), relative, Some(c.file_hash.clone())));
                        }
                        Some(_) => {
                            // The candidate map and the row disagree (row changed
                            // between the query and the lookup): hash normally.
                            to_hash.push((photo.clone(), relative, None));
                        }
                        None => {
                            deferred_unique.push((photo.clone(), relative, c.file_hash.clone()));
                        }
                    }
                }
                _ => {
                    // No cache row, old short hash, or a changed stamp.
                    to_hash.push((photo.clone(), relative, None));
                }
            }
        }

        // Pass 2a: hash candidates (verify) and unknown/stale files.
        let mut resolved: Vec<(PathBuf, String, String, i64, i64)> = Vec::new();
        let mut extra_hashes: HashSet<String> = HashSet::new();
        for (photo, relative, expected) in to_hash {
            let Some(fingerprint) = fingerprint_file(&photo, ScanItemKind::Photo, None) else {
                issues.push(ScanIssue {
                    path: photo.clone(),
                    message: "cannot read photo or calculate SHA-256".to_string(),
                });
                continue;
            };
            let matched = expected.as_deref() == Some(fingerprint.file_hash.as_str());
            if !matched {
                extra_hashes.insert(fingerprint.file_hash.clone());
            }
            resolved.push((photo, relative, fingerprint.file_hash, fingerprint.file_size, fingerprint.modified_nanos));
        }

        // Pass 2b: fresh cached rows with a unique hash that now shares that
        // hash with a file hashed on disk must be verified too.
        for (photo, relative, cached_hash) in deferred_unique {
            if !extra_hashes.contains(&cached_hash) {
                continue;
            }
            // Confirm with the cache that this hash still exists under the root
            // (rows may have been pruned since the walk), then hash the file.
            if cache.paths_for_hash_under(root, &cached_hash).is_empty() {
                continue;
            }
            let Some(fingerprint) = fingerprint_file(&photo, ScanItemKind::Photo, None) else {
                issues.push(ScanIssue {
                    path: photo.clone(),
                    message: "cannot read photo or calculate SHA-256".to_string(),
                });
                continue;
            };
            resolved.push((photo, relative, fingerprint.file_hash, fingerprint.file_size, fingerprint.modified_nanos));
        }

        // Emit the verified photos and their sidecars.
        for (photo, relative, file_hash, file_size, modified_nanos) in resolved {
            let identity = (root_key.clone(), relative.clone(), ScanItemKind::Photo);
            if seen.insert(identity) {
                items.push(ScanItem {
                    path: photo.clone(),
                    root_path: root.clone(),
                    root_key: root_key.clone(),
                    relative_path: relative,
                    kind: ScanItemKind::Photo,
                    file_hash,
                    file_size,
                    modified_nanos,
                });
            }
            for sidecar in crate::descriptions::existing_sidecars(&photo) {
                let Some(side_relative) = relative_path(root, &sidecar) else {
                    issues.push(ScanIssue {
                        path: sidecar.clone(),
                        message: "sidecar is outside its scan root".to_string(),
                    });
                    continue;
                };
                if let Some(fingerprint) = fingerprint_file(&sidecar, ScanItemKind::Sidecar, None) {
                    let identity = (root_key.clone(), side_relative.clone(), ScanItemKind::Sidecar);
                    if seen.insert(identity) {
                        items.push(ScanItem {
                            path: sidecar.clone(),
                            root_path: root.clone(),
                            root_key: root_key.clone(),
                            relative_path: side_relative,
                            kind: ScanItemKind::Sidecar,
                            file_hash: fingerprint.file_hash,
                            file_size: fingerprint.file_size,
                            modified_nanos: fingerprint.modified_nanos,
                        });
                    }
                } else {
                    issues.push(ScanIssue {
                        path: sidecar.clone(),
                        message: "cannot read sidecar or calculate SHA-256".to_string(),
                    });
                }
            }
        }
    }
    items.sort_by(|a, b| {
        (&a.root_key, &a.relative_path, a.kind.database_name())
            .cmp(&(&b.root_key, &b.relative_path, b.kind.database_name()))
    });
    Ok(ScanResult { items, issues })
}

#[allow(dead_code)]
pub fn volume_identity_for(path: &Path) -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetVolumeInformationW(
                lp_root_path_name: *const u16,
                lp_volume_name_buffer: *mut u16,
                n_volume_name_size: u32,
                lp_volume_serial_number: *mut u32,
                lp_maximum_component_length: *mut u32,
                lp_file_system_flags: *mut u32,
                lp_file_system_name_buffer: *mut u16,
                n_file_system_name_size: u32,
            ) -> i32;
        }

        let absolute = fs::canonicalize(path).ok().unwrap_or_else(|| path.to_path_buf());
        let components: Vec<Component<'_>> = absolute.components().collect();
        let root = match components.as_slice() {
            [Component::Prefix(prefix), Component::RootDir, ..] => {
                format!("{}\\", prefix.as_os_str().to_string_lossy())
            }
            [Component::RootDir, ..] => "\\".to_string(),
            _ => return None,
        };
        let root_w: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
        let mut serial = 0u32;
        let ok = unsafe {
            GetVolumeInformationW(
                root_w.as_ptr(),
                std::ptr::null_mut(),
                0,
                &mut serial,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            )
        };
        if ok != 0 {
            Some(format!("serial:{serial:08X}"))
        } else {
            None
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
        None
    }
}

#[allow(dead_code)]
pub fn resolve_root(
    saved: &LibraryRoot,
    candidates: &[PathBuf],
) -> Result<(ResolvedRoot, Option<PathBuf>), String> {
    if !saved.volume_identity.is_empty() {
        let saved_key = norm_key(&saved.root_path);
        if let Some(exact) = candidates.iter()
            .find(|candidate| norm_key(&candidate.display().to_string()) == saved_key)
        {
            if exact.is_dir() {
                let current_identity = volume_identity_for(exact);
                if current_identity.as_deref() != Some(saved.volume_identity.as_str()) {
                    return Ok((ResolvedRoot::Mismatched, Some(exact.clone())));
                }
            }
        }
        let mut matches: Vec<PathBuf> = Vec::new();
        for candidate in candidates {
            if candidate.is_dir()
                && volume_identity_for(candidate).as_deref() == Some(saved.volume_identity.as_str())
            {
                matches.push(candidate.clone());
            }
        }
        match matches.as_slice() {
            [candidate] => return Ok((ResolvedRoot::Confirmed, Some(candidate.clone()))),
            [] => return Ok((ResolvedRoot::Unavailable, None)),
            _ => return Ok((ResolvedRoot::Ambiguous, None)),
        }
    }
    let saved_key = norm_key(&saved.root_path);
    let exact = candidates.iter()
        .find(|candidate| norm_key(&candidate.display().to_string()) == saved_key);
    match exact {
        Some(candidate) if candidate.is_dir() => Ok((ResolvedRoot::Confirmed, Some(candidate.clone()))),
        _ => Ok((ResolvedRoot::Unavailable, None)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "thundercraft-photo-library-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scan_includes_only_photos_and_their_matching_sidecars() {
        let root = temp_dir("scope");
        fs::write(root.join("a.jpg"), b"photo-a").unwrap();
        fs::write(root.join("a.txt"), b"description").unwrap();
        fs::write(root.join("context.txt"), b"folder notes").unwrap();
        fs::write(root.join("notes.bin"), b"not a photo").unwrap();

        let scope = ScanScope::new(vec![root.clone()], Vec::new()).unwrap();
        let result = scan_roots(&scope, None).unwrap();
        assert_eq!(result.items.len(), 2);
        assert!(result.items.iter().any(|item| item.kind == ScanItemKind::Photo));
        assert!(result.items.iter().any(|item| item.kind == ScanItemKind::Sidecar));
        assert!(!result.items.iter().any(|item| item.path == root.join("context.txt")));
        assert!(!result.items.iter().any(|item| item.path == root.join("notes.bin")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn same_photo_bytes_have_the_same_hash_and_stamps_changed_bytes_change_hash() {
        let root = temp_dir("hashes");
        let a = root.join("a.jpg");
        let b = root.join("b.jpg");
        fs::write(&a, b"same bytes").unwrap();
        fs::write(&b, b"same bytes").unwrap();
        let ha = verified_hash(&a, None).unwrap();
        let hb = verified_hash(&b, None).unwrap();
        assert_eq!(ha, hb);
        fs::write(&b, b"different").unwrap();
        assert_ne!(verified_hash(&a, None).unwrap(), verified_hash(&b, None).unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_overlapping_roots_and_unavailable_roots() {
        let root = temp_dir("overlap");
        let child = root.join("photos");
        fs::create_dir_all(&child).unwrap();
        assert!(ScanScope::new(vec![root.clone(), child], Vec::new()).is_err());
        let _ = fs::remove_dir_all(&root);
        assert!(ScanScope::new(vec![root], Vec::new()).is_err());
    }

    #[test]
    fn skips_symlinks_and_reports_them() {
        let root = temp_dir("links");
        let target = root.join("target.jpg");
        fs::write(&target, b"photo").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, root.join("linked.jpg")).unwrap();
        }
        let scope = ScanScope::new(vec![root.clone()], Vec::new()).unwrap();
        let result = scan_roots(&scope, None).unwrap();
        #[cfg(unix)]
        assert!(result.issues.iter().any(|issue| issue.path.ends_with("linked.jpg")));
        let _ = fs::remove_dir_all(&root);
    }
}
