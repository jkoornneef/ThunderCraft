//! Local file-based photo cache (SQLite): one row per photo with the
//! basic metadata the person asked for — file name/path, width/height,
//! taken and edited dates,
//! ISO, GPS + altitude, city/province/country, EXIF orientation, a
//! SHA-256 file hash, and text description. The description and
//! the blurry / subjectless scores come from the photo's
//! Bulk-Photo-Descriptor sidecar (`IMG_0001.txt` beside
//! `IMG_0001.jpg`, see descriptions.rs) when one is there — stored
//! with the sidecar's own stamp so an edited or deleted text file
//! is noticed even when the photo file itself is untouched — or
//! from the photo's embedded IPTC/EXIF description otherwise.
//! The people field (face pass) still stays unknown for now.
//!
//! Freshness is by the file's own stamps *and* content: a cached
//! entry is reused only while the file's modified time (nanosecond
//! precision, so an in-place rotate/resize/convert within the same
//! second is still caught) and size both match *and* the stored
//! full-file SHA-256 still matches the bytes on disk — so an edit
//! that preserves the date stamp (same time, even same size) is
//! still caught and the row + thumbnail are rebuilt. Entering a
//! folder prunes rows for files under it (subfolders included, even
//! a subfolder deleted entirely) that no longer exist, a startup
//! sweep drops rows whose file is gone while its folder remains,
//! and every move / delete / rename / convert / resize path in the
//! app updates the rows. The same hash is stored per photo so a future
//! duplicate finder can group identical files by it (not built yet).
//!
//! Thumbnails are stored once per file fingerprint in a separate
//! `thumbs(hash, jpeg)` table: identical copies (backups, duplicates)
//! share one JPEG blob. Older databases that keep `photos.thumb_jpeg`
//! are migrated lazily on first read; `gc_thumbs` drops shared rows
//! no photo row references any more. Each photo also carries a
//! normalised `path_key` column (indexed) so branch operations
//! (prune, clear, rename) scan only the branch, not every row.
//!
//! The database file defaults to the per-user app-data folder
//! (`thundercraft/photo_cache.db`). Its location is changeable:
//! Cache Maintenance → "Change Database Location…" stores the
//! choice in `cache-location.txt` next to the default database
//! (see `default_db_path` for the full precedence, including the
//! `THUNDERCRAFT_CACHE_DB` override and the portable-mode marker
//! file that a later portable build will use). "Compact" is
//! SQLite's VACUUM.

use rusqlite::{params, Connection, OptionalExtension};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

/// One cached photo's metadata (thumbnail blob is stored alongside,
/// fetched separately so folder listings stay light).
#[derive(Clone, Debug, Default)]
pub struct CachedPhoto {
    pub path: String,
    pub filename: String,
    pub folder: String,
    pub width: i64,
    pub height: i64,
    pub taken_secs: i64,
    pub modified_secs: i64,
    /// Filesystem modified time in nanoseconds since the epoch — the
    /// exact value the freshness check compares against the file.
    pub modified_nanos: i64,
    pub file_size: i64,
    pub iso: Option<i64>,
    /// EXIF orientation 1-8 (the camera's intended rotation).
    pub orientation: i64,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub alt: Option<f64>,
    pub city: String,
    pub province: String,
    pub country: String,
    pub description: String,
    /// Which sidecar the description came from (empty when it was
    /// read from the photo's own metadata), with that file's
    /// (modified-nanos, size) stamp: a changed or deleted sidecar
    /// makes the row stale even when the photo is untouched.
    pub description_path: String,
    pub description_nanos: i64,
    pub description_size: i64,
    /// Quality scores from the description's leading tags
    /// (Bulk-Photo-Descriptor): None = not tagged / not known.
    pub blurry: Option<i64>,
    pub subjectless: Option<i64>,
    /// Prepared for the face pass (names/text); empty = none known.
    pub people: String,
    pub file_hash: String,
    /// The photo's EXIF/IPTC values ("group:property" keys) as
    /// `key<TAB>value` lines, so Properties / rename tokens keep
    /// working when a photo is built from the cache.
    pub meta_kv: String,
}

/// Normalised key for path comparisons (Windows paths are
/// case-insensitive and separator-agnostic): lower-case, forward
/// slashes become backslashes, trailing separators dropped (a drive
/// root like `c:\` keeps its separator).
pub fn norm_key(s: &str) -> String {
    let mut out: String = s.trim().replace('/', "\\").to_lowercase();
    while out.len() > 3 && out.ends_with('\\') {
        out.pop();
    }
    out
}

pub fn path_key(p: &Path) -> String {
    norm_key(&p.display().to_string())
}

/// True when `child` (a normalised key) is `branch` itself or lives
/// underneath it.
pub fn is_same_or_under(child: &str, branch: &str) -> bool {
    if child == branch {
        return true;
    }
    if branch.ends_with('\\') {
        // Drive root: everything on that drive is under it.
        return child.starts_with(branch);
    }
    child.starts_with(&format!("{}\\{}", branch, ""))
}

/// The file's (modified-nanos, size) stamp, for freshness checks.
pub fn fs_stamp(path: &Path) -> Option<(i64, i64)> {
    let meta = fs::metadata(path).ok()?;
    let nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    Some((nanos, meta.len().min(i64::MAX as u64) as i64))
}

impl CachedPhoto {
    /// Fresh = the file on disk still has exactly the stamps this
    /// entry was built from *and* its content still hashes to the
    /// stored value. The stamps catch ordinary edits; the hash
    /// catches an edit whose tool preserved the modified date
    /// (and possibly the size). Rows written before hashes existed
    /// (empty) fall back to the stamps alone; rows with a legacy
    /// short hash read as stale once, so they are rebuilt with a
    /// full SHA-256.
    pub fn is_fresh_for(&self, path: &Path) -> bool {
        match fs_stamp(path) {
            Some((nanos, size)) if nanos == self.modified_nanos && size == self.file_size => {
                if self.file_hash.is_empty() {
                    true
                } else if self.file_hash.len() != 64 {
                    false
                } else {
                    file_hash_hex(path).map(|h| h == self.file_hash).unwrap_or(false)
                }
            }
            _ => false,
        }
    }

    /// Stamp-only freshness (modified nanos + size): one `stat`, no
    /// file read. This is what the folder listing and the thumbnail
    /// cache lookup use so opening a folder never hashes every
    /// photo's whole file before anything can be drawn — that
    /// full-file hashing was the folder-switch freeze (seconds of
    /// locked UI while every photo, often a few MB each, was read
    /// and hashed twice). The full hash check (`is_fresh_for`) still
    /// runs, but on the background folder loader: it verifies each
    /// stamp-fresh entry's hash off the UI thread and rebuilds (and
    /// invalidates the thumbnail of) any photo whose content changed
    /// under identical stamps.
    pub fn is_stamp_fresh_for(&self, path: &Path) -> bool {
        match fs_stamp(path) {
            Some((nanos, size)) => nanos == self.modified_nanos && size == self.file_size,
            None => false,
        }
    }

    /// Is the stored description still the one the sidecar file on
    /// disk would give? Compares stamps only (one or two stats, no
    /// file read): no sidecar now + none stored = current (the
    /// description came from the photo's own metadata); a sidecar
    /// added, edited or deleted since the row was written = stale,
    /// so the loader re-reads it even though the photo is untouched.
    pub fn description_is_current_for(&self, path: &Path) -> bool {
        match crate::descriptions::find_sidecar(path) {
            None => self.description_nanos == 0 && self.description_size == 0,
            Some(sidecar) => {
                let (nanos, size) = fs_stamp(&sidecar).unwrap_or((0, 0));
                nanos == self.description_nanos && size == self.description_size
            }
        }
    }
}

/// Full-file SHA-256 over the file bytes, hex coded (64 chars).
/// Computed when a row is (re)built and whenever freshness is
/// checked against a stored hash; a changed hash means changed
/// content even if a tool preserved the timestamps. Identical
/// files always produce the identical hash, which is what a
/// future duplicate finder will group on (the finder itself is
/// not built yet). Pure-Rust SHA-256 (FIPS 180-4), streamed in
/// 64 KiB reads so large photos never sit whole in memory.
pub fn file_hash_hex(path: &Path) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hasher.finish_hex())
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    total_len: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            block: [0u8; 64],
            block_len: 0,
            total_len: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) =
            (state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA256_K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g; g = f; f = e;
            e = d.wrapping_add(t1);
            d = c; c = b; b = a;
            a = t1.wrapping_add(t2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.block_len > 0 {
            let take = (64 - self.block_len).min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            data = &data[take..];
            if self.block_len == 64 {
                let block = self.block;
                Self::compress(&mut self.state, &block);
                self.block_len = 0;
            }
        }
        while data.len() >= 64 {
            Self::compress(&mut self.state, &data[..64]);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.block[..data.len()].copy_from_slice(data);
            self.block_len = data.len();
        }
    }

    fn finish_hex(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.block_len != 56 {
            self.update(&[0]);
        }
        // Append the message length without counting it in total_len:
        // feed the 8 length bytes straight into the block buffer.
        self.block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.block;
        Self::compress(&mut self.state, &block);
        let mut out = String::with_capacity(64);
        for word in self.state {
            out.push_str(&format!("{:08x}", word));
        }
        out
    }
}

/// Encode a metadata map as sorted `key<TAB>value` lines.
pub fn meta_kv_encode(meta: &HashMap<String, String>) -> String {
    let mut keys: Vec<&String> = meta.keys().collect();
    keys.sort();
    let mut out = String::new();
    for k in keys {
        let v = meta[k].replace(['\n', '\r'], " ");
        out.push_str(k);
        out.push('\t');
        out.push_str(&v);
        out.push('\n');
    }
    out
}

pub fn meta_kv_decode(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('\t') {
            if !k.is_empty() {
                out.insert(k.to_string(), v.to_string());
            }
        }
    }
    out
}

pub struct PhotoCache {
    conn: Connection,
    path: PathBuf,
    /// Normalised excluded-branch keys, kept in memory for fast
    /// lookups (thumbnail workers ask on every job).
    exclusions: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct CacheStats {
    pub photos: i64,
    pub thumb_bytes: i64,
    pub db_bytes: u64,
}

/// One branch of the maintenance tree: a folder, how many photos sit
/// directly in it and in total underneath it, and its sub-branches.
#[derive(Clone, Debug)]
pub struct BranchNode {
    pub folder: PathBuf,
    pub direct: i64,
    pub total: i64,
    pub children: Vec<BranchNode>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibraryRoot {
    pub root_path: String,
    pub root_key: String,
    pub volume_identity: String,
    pub role: String,
    pub updated_secs: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackupLink {
    pub first_root_key: String,
    pub second_root_key: String,
    pub relationship: String,
    pub updated_secs: i64,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibrarySnapshot {
    pub id: i64,
    pub scope_key: String,
    pub completed_secs: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibraryObservation {
    pub snapshot_id: i64,
    pub root_key: String,
    pub relative_path: String,
    pub kind: String,
    pub file_hash: String,
    pub file_size: i64,
    pub modified_nanos: i64,
}

/// Build the maintenance tree from per-folder direct counts:
/// every ancestor folder appears (even with no direct photos), and
/// totals count all descendants.
pub fn build_branch_tree(counts: &[(PathBuf, i64)]) -> Vec<BranchNode> {
    let mut direct: BTreeMap<PathBuf, i64> = BTreeMap::new();
    for (folder, n) in counts {
        *direct.entry(folder.clone()).or_insert(0) += *n;
        let mut cur = folder.parent().map(|p| p.to_path_buf());
        while let Some(p) = cur {
            direct.entry(p.clone()).or_insert(0);
            cur = p.parent().map(|x| x.to_path_buf());
        }
    }
    fn build(folder: &PathBuf, direct: &BTreeMap<PathBuf, i64>) -> BranchNode {
        let mut children: Vec<BranchNode> = direct
            .keys()
            .filter(|k| k.parent() == Some(folder.as_path()))
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .map(|c| build(&c, direct))
            .collect();
        children.sort_by_key(|c| c.folder.display().to_string().to_lowercase());
        let own = direct.get(folder).copied().unwrap_or(0);
        let total = own + children.iter().map(|c| c.total).sum::<i64>();
        BranchNode { folder: folder.clone(), direct: own, total, children }
    }
    let roots: Vec<PathBuf> = direct
        .keys()
        .filter(|k| match k.parent() {
            Some(p) => !direct.contains_key(p),
            None => true,
        })
        .cloned()
        .collect();
    let mut nodes: Vec<BranchNode> = roots.iter().map(|r| build(r, &direct)).collect();
    nodes.sort_by_key(|n| n.folder.display().to_string().to_lowercase());
    nodes
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS photos(
    path TEXT PRIMARY KEY,
    filename TEXT,
    folder TEXT,
    width INTEGER,
    height INTEGER,
    taken_secs INTEGER,
    modified_secs INTEGER,
    modified_nanos INTEGER,
    file_size INTEGER,
    iso INTEGER,
    orientation INTEGER,
    lat REAL,
    lon REAL,
    alt REAL,
    city TEXT,
    province TEXT,
    country TEXT,
    description TEXT,
    blurry INTEGER,
    subjectless INTEGER,
    people TEXT,
    file_hash TEXT,
    meta_kv TEXT,
    thumb_jpeg BLOB,
    cached_at_secs INTEGER,
    description_path TEXT,
    description_nanos INTEGER,
    description_size INTEGER,
    path_key TEXT
);
CREATE INDEX IF NOT EXISTS idx_photos_folder ON photos(folder);
CREATE TABLE IF NOT EXISTS thumbs(
    hash TEXT PRIMARY KEY,
    jpeg BLOB NOT NULL,
    cached_at_secs INTEGER
);
CREATE TABLE IF NOT EXISTS excluded_folders(path TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT);
CREATE TABLE IF NOT EXISTS library_roots(
    root_key TEXT PRIMARY KEY,
    root_path TEXT NOT NULL,
    volume_identity TEXT NOT NULL DEFAULT '',
    role TEXT NOT NULL DEFAULT '',
    updated_secs INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS backup_links(
    first_root_key TEXT NOT NULL,
    second_root_key TEXT NOT NULL,
    relationship TEXT NOT NULL,
    updated_secs INTEGER NOT NULL,
    PRIMARY KEY(first_root_key, second_root_key)
);
CREATE TABLE IF NOT EXISTS protected_folders(
    path_key TEXT PRIMARY KEY,
    path TEXT NOT NULL,
    updated_secs INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS library_snapshots(
    id INTEGER PRIMARY KEY,
    scope_key TEXT NOT NULL,
    completed_secs INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS library_observations(
    snapshot_id INTEGER NOT NULL,
    root_key TEXT NOT NULL,
    relative_path TEXT NOT NULL,
    kind TEXT NOT NULL,
    file_hash TEXT NOT NULL,
    file_size INTEGER NOT NULL,
    modified_nanos INTEGER NOT NULL,
    PRIMARY KEY(snapshot_id, root_key, relative_path, kind)
);
CREATE INDEX IF NOT EXISTS idx_library_observations_hash
    ON library_observations(file_hash);
CREATE TABLE IF NOT EXISTS library_plans(
    plan_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    scope_key TEXT NOT NULL,
    payload TEXT NOT NULL,
    created_secs INTEGER NOT NULL
);
";

/// SQL range for a normalised branch key (`norm_key` form). Every
/// stored `path_key` inside the branch is either the branch itself
/// or starts with `branch\`; for a drive root (`c:\`) it starts
/// with the branch as stored. The last byte of the prefix is always
/// `\` (0x5C), so replacing it with `]` (0x5D) gives an exclusive
/// upper bound for every name under it. Returns (prefix, upper).
fn branch_sql_range(branch: &str) -> Option<(String, String)> {
    if branch.is_empty() {
        return None;
    }
    let prefix = if branch.ends_with('\\') { branch.to_string() } else { format!("{}\\", branch) };
    let mut upper = prefix.clone();
    upper.pop();
    upper.push(']');
    Some((prefix, upper))
}

impl PhotoCache {
    pub fn open_default() -> Result<Self, String> {
        Self::open_at(default_db_path())
    }

    pub fn open_at(path: PathBuf) -> Result<Self, String> {
        if let Some(par) = path.parent() {
            fs::create_dir_all(par).map_err(|e| format!("cache folder: {}", e))?;
        }
        let conn = Connection::open(&path).map_err(|e| format!("open cache {}: {}", path.display(), e))?;
        conn.busy_timeout(std::time::Duration::from_secs(5)).map_err(|e| e.to_string())?;
        // Keep hot database pages in memory: a cache covering several
        // backup drives can be many GB, and SQLite's default page
        // cache is only about 2 MB. Negative = KiB (64 MiB here).
        conn.execute_batch("PRAGMA cache_size = -65536")
            .map_err(|e| format!("cache pragma: {}", e))?;
        conn.execute_batch(SCHEMA).map_err(|e| format!("cache schema: {}", e))?;
        // v2: the description sidecar's path + stamp columns, added
        // to databases created before descriptions were stored
        // (CREATE TABLE IF NOT EXISTS above does not add columns).
        {
            let mut cols: Vec<String> = Vec::new();
            if let Ok(mut stmt) = conn.prepare("PRAGMA table_info(photos)") {
                if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
                    cols = rows.filter_map(|r| r.ok()).collect();
                }
            }
            for (name, ddl) in [
                ("description_path", "ALTER TABLE photos ADD COLUMN description_path TEXT"),
                ("description_nanos", "ALTER TABLE photos ADD COLUMN description_nanos INTEGER"),
                ("description_size", "ALTER TABLE photos ADD COLUMN description_size INTEGER"),
                ("path_key", "ALTER TABLE photos ADD COLUMN path_key TEXT"),
            ] {
                if !cols.iter().any(|c| c == name) {
                    conn.execute(ddl, []).map_err(|e| format!("cache schema migration: {}", e))?;
                }
            }
        }
        // v3 backfill: normalised path keys for the indexed branch
        // queries. Runs once for databases created before path_key
        // existed; one transaction so a large cache is not fsynced
        // row by row.
        {
            let rows: Vec<(i64, String)> = match conn.prepare(
                "SELECT rowid, path FROM photos WHERE path_key IS NULL OR path_key = ''",
            ) {
                Ok(mut stmt) => stmt
                    .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                    .ok()
                    .map(|it| it.filter_map(|r| r.ok()).collect())
                    .unwrap_or_default(),
                Err(_) => Vec::new(),
            };
            if !rows.is_empty() {
                let tx = conn.unchecked_transaction().map_err(|e| format!("cache schema v3: {}", e))?;
                for (rowid, p) in rows {
                    tx.execute(
                        "UPDATE photos SET path_key = ?1 WHERE rowid = ?2",
                        params![norm_key(&p), rowid],
                    )
                    .map_err(|e| format!("cache schema v3 backfill: {}", e))?;
                }
                tx.commit().map_err(|e| format!("cache schema v3 commit: {}", e))?;
            }
        }
        // Branch prefix scans (path_key) and shared-thumbnail garbage
        // collection (file_hash). Created after the backfill so a large
        // migration builds each index once.
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_photos_path_key ON photos(path_key);\n             CREATE INDEX IF NOT EXISTS idx_photos_file_hash ON photos(file_hash);",
        )
        .map_err(|e| format!("cache schema v3 index: {}", e))?;
        conn.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES('version', '4')",
            [],
        )
        .map_err(|e| e.to_string())?;
        conn.execute("UPDATE meta SET value = '4' WHERE key = 'version'", [])
            .map_err(|e| e.to_string())?;
        let mut cache = Self { conn, path, exclusions: Vec::new() };
        cache.exclusions = cache.load_exclusions()?;
        Ok(cache)
    }

    fn load_exclusions(&self) -> Result<Vec<String>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT path FROM excluded_folders")
            .map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for r in rows {
            let p = r.map_err(|e| e.to_string())?;
            out.push(norm_key(&p));
        }
        Ok(out)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    #[allow(dead_code)]
    pub fn upsert_library_root(
        &self,
        root: &Path,
        volume_identity: &str,
        role: &str,
    ) -> Result<(), String> {
        let root_path = root.display().to_string();
        let root_key = path_key(root);
        if root_key.is_empty() {
            return Err("library root path is empty".to_string());
        }
        self.conn.execute(
            "INSERT INTO library_roots(root_key, root_path, volume_identity, role, updated_secs)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(root_key) DO UPDATE SET
                root_path=excluded.root_path,
                volume_identity=excluded.volume_identity,
                role=excluded.role,
                updated_secs=excluded.updated_secs",
            params![root_key, root_path, volume_identity, role, now_secs()],
        ).map_err(|e| format!("save library root: {e}"))?;
        Ok(())
    }

    pub fn library_roots(&self) -> Result<Vec<LibraryRoot>, String> {
        let mut stmt = self.conn.prepare(
            "SELECT root_key, root_path, volume_identity, role, updated_secs
             FROM library_roots ORDER BY root_key",
        ).map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |row| Ok(LibraryRoot {
            root_key: row.get(0)?,
            root_path: row.get(1)?,
            volume_identity: row.get(2)?,
            role: row.get(3)?,
            updated_secs: row.get(4)?,
        })).map_err(|e| e.to_string())?;
        rows.map(|row| row.map_err(|e| e.to_string()))
            .collect()
    }

    #[allow(dead_code)]
    pub fn remove_library_root(&self, root: &Path) -> Result<usize, String> {
        let key = path_key(root);
        let n = self.conn.execute(
            "DELETE FROM library_roots WHERE root_key=?1",
            params![key],
        ).map_err(|e| e.to_string())?;
        self.conn.execute(
            "DELETE FROM backup_links
             WHERE first_root_key=?1 OR second_root_key=?1",
            params![key],
        ).map_err(|e| e.to_string())?;
        Ok(n)
    }

    #[allow(dead_code)]
    pub fn upsert_backup_link(
        &self,
        first: &Path,
        second: &Path,
        relationship: &str,
    ) -> Result<(), String> {
        let mut first_key = path_key(first);
        let mut second_key = path_key(second);
        if first_key.is_empty() || second_key.is_empty() {
            return Err("backup link root path is empty".to_string());
        }
        if first_key == second_key {
            return Err("backup link roots must be different".to_string());
        }
        if first_key > second_key {
            std::mem::swap(&mut first_key, &mut second_key);
        }
        self.conn.execute(
            "INSERT INTO backup_links(first_root_key, second_root_key, relationship, updated_secs)
             VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(first_root_key, second_root_key) DO UPDATE SET
                relationship=excluded.relationship,
                updated_secs=excluded.updated_secs",
            params![first_key, second_key, relationship, now_secs()],
        ).map_err(|e| format!("save backup link: {e}"))?;
        Ok(())
    }

    pub fn backup_links(&self) -> Result<Vec<BackupLink>, String> {
        let mut stmt = self.conn.prepare(
            "SELECT first_root_key, second_root_key, relationship, updated_secs
             FROM backup_links ORDER BY first_root_key, second_root_key",
        ).map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |row| Ok(BackupLink {
            first_root_key: row.get(0)?,
            second_root_key: row.get(1)?,
            relationship: row.get(2)?,
            updated_secs: row.get(3)?,
        })).map_err(|e| e.to_string())?;
        rows.map(|row| row.map_err(|e| e.to_string()))
            .collect()
    }

    #[allow(dead_code)]
    pub fn remove_backup_link(&self, first: &Path, second: &Path) -> Result<usize, String> {
        let mut first_key = path_key(first);
        let mut second_key = path_key(second);
        if first_key > second_key {
            std::mem::swap(&mut first_key, &mut second_key);
        }
        self.conn.execute(
            "DELETE FROM backup_links
             WHERE first_root_key=?1 AND second_root_key=?2",
            params![first_key, second_key],
        ).map_err(|e| e.to_string())
    }

    #[allow(dead_code)]
    pub fn protect_library_folder(&self, folder: &Path) -> Result<(), String> {
        let display = folder.display().to_string();
        let key = path_key(folder);
        if key.is_empty() {
            return Err("protected folder path is empty".to_string());
        }
        self.conn.execute(
            "INSERT INTO protected_folders(path_key, path, updated_secs)
             VALUES(?1, ?2, ?3)
             ON CONFLICT(path_key) DO UPDATE SET path=excluded.path, updated_secs=excluded.updated_secs",
            params![key, display, now_secs()],
        ).map_err(|e| format!("protect folder: {e}"))?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn unprotect_library_folder(&self, folder: &Path) -> Result<bool, String> {
        let n = self.conn.execute(
            "DELETE FROM protected_folders WHERE path_key=?1",
            params![path_key(folder)],
        ).map_err(|e| e.to_string())?;
        Ok(n > 0)
    }

    pub fn protected_library_folders(&self) -> Result<Vec<PathBuf>, String> {
        let mut stmt = self.conn.prepare(
            "SELECT path FROM protected_folders ORDER BY path",
        ).map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        rows.map(|row| row.map(PathBuf::from).map_err(|e| e.to_string()))
            .collect()
    }

    #[allow(dead_code)]
    pub fn is_library_folder_protected(&self, path: &Path) -> bool {
        let key = path_key(path);
        match self.conn.prepare("SELECT path_key FROM protected_folders") {
            Ok(mut stmt) => match stmt.query_map([], |row| row.get::<_, String>(0)) {
                Ok(rows) => rows.filter_map(|row| row.ok()).any(|branch| {
                    key == branch || key.starts_with(&format!("{branch}\\"))
                }),
                Err(_) => false,
            },
            Err(_) => false,
        }
    }

    pub fn create_library_snapshot(&self, scope_key: &str) -> Result<i64, String> {
        self.conn.execute(
            "INSERT INTO library_snapshots(scope_key, completed_secs) VALUES(?1, ?2)",
            params![scope_key, now_secs()],
        ).map_err(|e| format!("create library snapshot: {e}"))?;
        Ok(self.conn.last_insert_rowid())
    }

    #[allow(dead_code)]
    pub fn save_library_observation(
        &self,
        snapshot_id: i64,
        observation: &LibraryObservation,
    ) -> Result<(), String> {
        self.conn.execute(
            "INSERT INTO library_observations(
                snapshot_id, root_key, relative_path, kind, file_hash, file_size, modified_nanos
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(snapshot_id, root_key, relative_path, kind) DO UPDATE SET
                file_hash=excluded.file_hash,
                file_size=excluded.file_size,
                modified_nanos=excluded.modified_nanos",
            params![
                snapshot_id,
                observation.root_key,
                observation.relative_path,
                observation.kind,
                observation.file_hash,
                observation.file_size,
                observation.modified_nanos,
            ],
        ).map_err(|e| format!("save library observation: {e}"))?;
        Ok(())
    }

    pub fn save_library_observations(
        &self,
        snapshot_id: i64,
        observations: &[LibraryObservation],
    ) -> Result<usize, String> {
        let tx = self.conn.unchecked_transaction()
            .map_err(|e| format!("library snapshot transaction: {e}"))?;
        let mut saved = 0usize;
        for observation in observations {
            saved += tx.execute(
                "INSERT INTO library_observations(
                    snapshot_id, root_key, relative_path, kind, file_hash, file_size, modified_nanos
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(snapshot_id, root_key, relative_path, kind) DO UPDATE SET
                    file_hash=excluded.file_hash,
                    file_size=excluded.file_size,
                    modified_nanos=excluded.modified_nanos",
                params![
                    snapshot_id,
                    observation.root_key,
                    observation.relative_path,
                    observation.kind,
                    observation.file_hash,
                    observation.file_size,
                    observation.modified_nanos,
                ],
            ).map_err(|e| format!("save library observations: {e}"))?;
        }
        tx.commit().map_err(|e| format!("commit library observations: {e}"))?;
        Ok(saved)
    }

    #[allow(dead_code)]
    pub fn latest_library_snapshot(&self, scope_key: &str) -> Result<Option<LibrarySnapshot>, String> {
        self.conn.query_row(
            "SELECT id, scope_key, completed_secs
             FROM library_snapshots
             WHERE scope_key=?1
             ORDER BY id DESC LIMIT 1",
            params![scope_key],
            |row| Ok(LibrarySnapshot {
                id: row.get(0)?,
                scope_key: row.get(1)?,
                completed_secs: row.get(2)?,
            }),
        ).optional().map_err(|e| e.to_string())
    }

    #[allow(dead_code)]
    pub fn library_observations(&self, snapshot_id: i64) -> Result<Vec<LibraryObservation>, String> {
        let mut stmt = self.conn.prepare(
            "SELECT snapshot_id, root_key, relative_path, kind, file_hash, file_size, modified_nanos
             FROM library_observations
             WHERE snapshot_id=?1
             ORDER BY root_key, relative_path, kind",
        ).map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params![snapshot_id], |row| Ok(LibraryObservation {
            snapshot_id: row.get(0)?,
            root_key: row.get(1)?,
            relative_path: row.get(2)?,
            kind: row.get(3)?,
            file_hash: row.get(4)?,
            file_size: row.get(5)?,
            modified_nanos: row.get(6)?,
        })).map_err(|e| e.to_string())?;
        rows.map(|row| row.map_err(|e| e.to_string()))
            .collect()
    }

    #[allow(dead_code)]
    pub fn exact_hash_groups(&self, snapshot_id: i64) -> Result<Vec<(String, Vec<LibraryObservation>)>, String> {
        let observations = self.library_observations(snapshot_id)?;
        let mut grouped: BTreeMap<String, Vec<LibraryObservation>> = BTreeMap::new();
        for observation in observations {
            if observation.kind == "photo" && observation.file_hash.len() == 64 {
                grouped.entry(observation.file_hash.clone()).or_default().push(observation);
            }
        }
        Ok(grouped.into_iter()
            .filter(|(_, members)| members.len() > 1)
            .collect())
    }

    pub fn save_library_plan(
        &self,
        plan_id: &str,
        kind: &str,
        scope_key: &str,
        payload: &str,
    ) -> Result<(), String> {
        self.conn.execute(
            "INSERT INTO library_plans(plan_id, kind, scope_key, payload, created_secs)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(plan_id) DO UPDATE SET
                kind=excluded.kind,
                scope_key=excluded.scope_key,
                payload=excluded.payload,
                created_secs=excluded.created_secs",
            params![plan_id, kind, scope_key, payload, now_secs()],
        ).map_err(|e| format!("save library plan: {e}"))?;
        Ok(())
    }

    pub fn load_library_plan(&self, plan_id: &str) -> Result<Option<(String, String, String)>, String> {
        self.conn.query_row(
            "SELECT kind, scope_key, payload FROM library_plans WHERE plan_id=?1",
            params![plan_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional().map_err(|e| e.to_string())
    }

    #[allow(dead_code)]
    pub fn delete_library_plan(&self, plan_id: &str) -> Result<bool, String> {
        let n = self.conn.execute(
            "DELETE FROM library_plans WHERE plan_id=?1",
            params![plan_id],
        ).map_err(|e| e.to_string())?;
        Ok(n > 0)
    }

    #[allow(dead_code)]
    pub fn prune_library_plans(&self, older_than_secs: i64) -> Result<usize, String> {
        self.conn.execute(
            "DELETE FROM library_plans WHERE created_secs < ?1",
            params![older_than_secs],
        ).map_err(|e| e.to_string())
    }

    pub fn stats(&self) -> CacheStats {
        let photos = self
            .conn
            .query_row("SELECT COUNT(*) FROM photos", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0);
        // Shared thumbnails plus any inline legacy blobs that have not
        // been migrated yet.
        let shared = self
            .conn
            .query_row("SELECT COALESCE(SUM(LENGTH(jpeg)), 0) FROM thumbs", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0);
        let legacy = self
            .conn
            .query_row("SELECT COALESCE(SUM(LENGTH(thumb_jpeg)), 0) FROM photos", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0);
        let db_bytes = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        CacheStats { photos, thumb_bytes: shared + legacy, db_bytes }
    }

    fn row_to_cached(row: &rusqlite::Row) -> rusqlite::Result<CachedPhoto> {
        Ok(CachedPhoto {
            path: row.get(0)?,
            filename: row.get(1)?,
            folder: row.get(2)?,
            width: row.get(3)?,
            height: row.get(4)?,
            taken_secs: row.get(5)?,
            modified_secs: row.get(6)?,
            modified_nanos: row.get(7)?,
            file_size: row.get(8)?,
            iso: row.get(9)?,
            orientation: row.get(10)?,
            lat: row.get(11)?,
            lon: row.get(12)?,
            alt: row.get(13)?,
            city: row.get(14)?,
            province: row.get(15)?,
            country: row.get(16)?,
            description: row.get(17)?,
            blurry: row.get(18)?,
            subjectless: row.get(19)?,
            people: row.get(20)?,
            file_hash: row.get(21)?,
            meta_kv: row.get(22)?,
            description_path: row.get::<_, Option<String>>(23)?.unwrap_or_default(),
            description_nanos: row.get::<_, Option<i64>>(24)?.unwrap_or(0),
            description_size: row.get::<_, Option<i64>>(25)?.unwrap_or(0),
        })
    }

    const SELECT_COLS: &'static str = "path, filename, folder, width, height, taken_secs, modified_secs, modified_nanos, file_size, iso, orientation, lat, lon, alt, city, province, country, description, blurry, subjectless, people, file_hash, meta_kv, COALESCE(description_path,''), COALESCE(description_nanos,0), COALESCE(description_size,0)";

    pub fn get(&self, path: &Path) -> Option<CachedPhoto> {
        let sql = format!("SELECT {} FROM photos WHERE path = ?1", Self::SELECT_COLS);
        self.conn.query_row(&sql, params![path.display().to_string()], Self::row_to_cached).ok()
    }

    /// The cached thumbnail for a photo: looked up by the row's file
    /// fingerprint in the shared `thumbs` table, so identical copies
    /// share one blob. An older database's inline `photos.thumb_jpeg`
    /// blob (full hash rows) is moved into the shared table on first
    /// read (lazy migration) and returned. Rows without a full
    /// fingerprint keep their inline blob until they are rebuilt.
    pub fn thumbnail_jpeg(&self, path: &Path) -> Option<Vec<u8>> {
        let key = path.display().to_string();
        let (hash, legacy): (String, Option<Vec<u8>>) = self
            .conn
            .query_row(
                "SELECT COALESCE(file_hash, ''), thumb_jpeg FROM photos WHERE path = ?1",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()?;
        if hash.len() != 64 {
            return legacy.filter(|b| !b.is_empty());
        }
        let shared: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT jpeg FROM thumbs WHERE hash = ?1",
                params![hash],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .ok()
            .filter(|b| !b.is_empty());
        if shared.is_some() {
            // The row may also still carry a stale inline copy (e.g. a
            // database that was only partly migrated): drop it.
            if legacy.is_some() {
                let _ = self.conn.execute(
                    "UPDATE photos SET thumb_jpeg = NULL WHERE path = ?1",
                    params![key],
                );
            }
            return shared;
        }
        let old = legacy.filter(|b| !b.is_empty())?;
        let now = now_secs();
        let _ = self.conn.execute(
            "INSERT OR IGNORE INTO thumbs(hash, jpeg, cached_at_secs) VALUES(?1, ?2, ?3)",
            params![hash, old.as_slice(), now],
        );
        let _ = self.conn.execute(
            "UPDATE photos SET thumb_jpeg = NULL WHERE path = ?1",
            params![key],
        );
        Some(old)
    }

    /// Drop one shared thumbnail when no photo row references its
    /// hash any more (used after a single-row delete or hash change).
    fn gc_thumb_for_hash(&self, hash: &str) -> usize {
        if hash.len() != 64 {
            return 0;
        }
        self.conn
            .execute(
                "DELETE FROM thumbs WHERE hash = ?1 AND NOT EXISTS (SELECT 1 FROM photos WHERE file_hash = ?1)",
                params![hash],
            )
            .unwrap_or(0)
    }

    /// Drop every shared thumbnail that no photo row references any
    /// more. Called after bulk row removals and at startup/compact,
    /// so orphans (a crash between the two deletes, or a hash change
    /// on refresh) live only until the next run.
    pub fn gc_thumbs(&self) -> usize {
        self.conn
            .execute(
                "DELETE FROM thumbs WHERE NOT EXISTS (SELECT 1 FROM photos WHERE photos.file_hash = thumbs.hash)",
                [],
            )
            .unwrap_or(0)
    }

    #[allow(dead_code)]
    pub fn has_thumbnail(&self, path: &Path) -> bool {
        self.thumbnail_jpeg(path).map(|b| !b.is_empty()).unwrap_or(false)
    }

    /// Insert or refresh a photo's metadata. Any previously cached
    /// thumbnail is dropped: this is called when the entry was
    /// missing or stale, and the fresh thumbnail is stored
    /// separately once the thumbnail workers render it.
    pub fn put_metadata(&self, e: &CachedPhoto) -> Result<(), String> {
        let now = now_secs();
        let path_key = norm_key(&e.path);
        self.conn
            .execute(
                "INSERT INTO photos(path, filename, folder, width, height, taken_secs, modified_secs, modified_nanos, file_size, iso, orientation, lat, lon, alt, city, province, country, description, blurry, subjectless, people, file_hash, meta_kv, thumb_jpeg, cached_at_secs, description_path, description_nanos, description_size, path_key)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,NULL,?24,?25,?26,?27,?28)
                 ON CONFLICT(path) DO UPDATE SET
                   filename=excluded.filename, folder=excluded.folder, width=excluded.width, height=excluded.height,
                   taken_secs=excluded.taken_secs, modified_secs=excluded.modified_secs, modified_nanos=excluded.modified_nanos,
                   file_size=excluded.file_size, iso=excluded.iso, orientation=excluded.orientation,
                   lat=excluded.lat, lon=excluded.lon, alt=excluded.alt, city=excluded.city,
                   province=excluded.province, country=excluded.country, description=excluded.description,
                   blurry=excluded.blurry, subjectless=excluded.subjectless, people=excluded.people,
                   file_hash=excluded.file_hash, meta_kv=excluded.meta_kv, thumb_jpeg=NULL,
                   cached_at_secs=excluded.cached_at_secs,
                   description_path=excluded.description_path, description_nanos=excluded.description_nanos,
                   description_size=excluded.description_size, path_key=excluded.path_key",
                params![
                    e.path, e.filename, e.folder, e.width, e.height, e.taken_secs, e.modified_secs,
                    e.modified_nanos, e.file_size, e.iso, e.orientation, e.lat, e.lon, e.alt, e.city,
                    e.province, e.country, e.description, e.blurry, e.subjectless, e.people,
                    e.file_hash, e.meta_kv, now, e.description_path, e.description_nanos, e.description_size,
                    path_key
                ],
            )
            .map_err(|x| x.to_string())?;
        Ok(())
    }

    /// Refresh only the description fields (sidecar edited, added
    /// or removed while the photo itself is unchanged): unlike
    /// `put_metadata` this keeps the cached thumbnail.
    pub fn update_description(
        &self,
        path: &Path,
        description_path: &str,
        description_nanos: i64,
        description_size: i64,
        description: &str,
        blurry: Option<i64>,
        subjectless: Option<i64>,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE photos SET description_path = ?1, description_nanos = ?2, description_size = ?3, description = ?4, blurry = ?5, subjectless = ?6 WHERE path = ?7",
                params![
                    description_path,
                    description_nanos,
                    description_size,
                    description,
                    blurry,
                    subjectless,
                    path.display().to_string()
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Store (or replace) the cached thumbnail JPEG for a photo.
    /// With a full file fingerprint the blob goes into the shared
    /// `thumbs` table keyed by that hash (so identical copies share
    /// one blob); a row without one keeps the inline legacy blob.
    /// Creates a minimal row when the metadata row is not there yet
    /// (a refined thumbnail can land before any metadata write).
    pub fn put_thumbnail(&self, path: &Path, jpeg: &[u8]) -> Result<(), String> {
        let key = path.display().to_string();
        let now = now_secs();
        let hash: Option<String> = self
            .conn
            .query_row(
                "SELECT COALESCE(file_hash, '') FROM photos WHERE path = ?1",
                params![key],
                |r| r.get(0),
            )
            .ok();
        match hash {
            Some(h) if h.len() == 64 => {
                self.conn
                    .execute(
                        "INSERT INTO thumbs(hash, jpeg, cached_at_secs) VALUES(?1, ?2, ?3)
                         ON CONFLICT(hash) DO UPDATE SET jpeg = excluded.jpeg, cached_at_secs = excluded.cached_at_secs",
                        params![h, jpeg, now],
                    )
                    .map_err(|e| e.to_string())?;
                self.conn
                    .execute(
                        "UPDATE photos SET thumb_jpeg = NULL, cached_at_secs = ?1 WHERE path = ?2",
                        params![now, key],
                    )
                    .map_err(|e| e.to_string())?;
            }
            Some(_) => {
                self.conn
                    .execute(
                        "UPDATE photos SET thumb_jpeg = ?1, cached_at_secs = ?2 WHERE path = ?3",
                        params![jpeg, now, key],
                    )
                    .map_err(|e| e.to_string())?;
            }
            None => {
                let filename = path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                let folder = path.parent().map(|p| p.display().to_string()).unwrap_or_default();
                let (nanos, size) = fs_stamp(path).unwrap_or((0, 0));
                self.conn
                    .execute(
                        "INSERT OR IGNORE INTO photos(path, path_key, filename, folder, width, height, taken_secs, modified_secs, modified_nanos, file_size, iso, orientation, lat, lon, alt, city, province, country, description, people, file_hash, meta_kv, thumb_jpeg, cached_at_secs, description_path, description_nanos, description_size)
                         VALUES(?1,?2,?3,?4,0,0,0,?5,?6,?7,NULL,1,NULL,NULL,NULL,'','','', '', '', '', '', ?8, ?9, '', 0, 0)",
                        params![key, norm_key(&key), filename, folder, nanos / 1_000_000_000, nanos, size, jpeg, now],
                    )
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    pub fn remove(&self, path: &Path) -> usize {
        let key = path.display().to_string();
        let hash: Option<String> = self
            .conn
            .query_row(
                "SELECT COALESCE(file_hash, '') FROM photos WHERE path = ?1",
                params![key],
                |r| r.get(0),
            )
            .ok();
        let n = self
            .conn
            .execute("DELETE FROM photos WHERE path = ?1", params![key])
            .unwrap_or(0);
        if n > 0 {
            if let Some(h) = hash {
                // Only this row's hash can have become unreferenced.
                self.gc_thumb_for_hash(&h);
            }
        }
        n
    }

    fn all_paths(&self) -> Vec<String> {
        let mut stmt = match self.conn.prepare("SELECT path FROM photos") {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = match stmt.query_map([], |r| r.get::<_, String>(0)) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };
        rows.filter_map(|r| r.ok()).collect()
    }

    /// Cached photo paths in or under a normalised branch key, using
    /// the `path_key` index (prefix range) instead of scanning every
    /// row in the database.
    fn paths_under(&self, branch: &str, prefix: &str, upper: &str) -> Vec<String> {
        let mut out = Vec::new();
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT path FROM photos WHERE path_key = ?1 OR (path_key >= ?2 AND path_key < ?3)",
        ) else {
            return out;
        };
        if let Ok(rows) = stmt.query_map(params![branch, prefix, upper], |r| r.get::<_, String>(0)) {
            out = rows.filter_map(|r| r.ok()).collect();
        }
        out
    }

    /// Duplicate scan stage 1: rows under a folder branch whose stored
    /// SHA-256 hash occurs at least twice in the same branch. Returns
    /// the total number of cached rows under the branch (0 = the
    /// folder has never been cached, so the fast path cannot be used)
    /// and the candidate rows as (path, file_hash, modified_nanos,
    /// file_size). Rows with an empty or short legacy hash are left
    /// out; the caller hashes those files normally.
    pub fn duplicate_candidates_under(&self, folder: &Path) -> (usize, Vec<(String, String, i64, i64)>) {
        let branch = path_key(folder);
        let Some((prefix, upper)) = branch_sql_range(&branch) else { return (0, Vec::new()) };
        let total: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM photos WHERE path_key = ?1 OR (path_key >= ?2 AND path_key < ?3)",
                params![branch, prefix, upper],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let mut out = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT path, file_hash, modified_nanos, file_size FROM photos \
             WHERE (path_key = ?1 OR (path_key >= ?2 AND path_key < ?3)) \
               AND length(file_hash) = 64 \
               AND file_hash IN (SELECT file_hash FROM photos \
                   WHERE (path_key = ?1 OR (path_key >= ?2 AND path_key < ?3)) \
                     AND length(file_hash) = 64 \
                   GROUP BY file_hash HAVING COUNT(*) >= 2)",
        ) {
            if let Ok(rows) = stmt.query_map(params![branch, prefix, upper], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))
            }) {
                out = rows.filter_map(|r| r.ok()).collect();
            }
        }
        (total.max(0) as usize, out)
    }

    /// Rows under a folder branch that carry one hash. The duplicate
    /// fast path uses this to pull in cached rows that share a hash
    /// with a file that had to be hashed on disk (no cache row, stale
    /// row, or a candidate whose hash no longer matches).
    pub fn paths_for_hash_under(&self, folder: &Path, hash: &str) -> Vec<String> {
        let branch = path_key(folder);
        let Some((prefix, upper)) = branch_sql_range(&branch) else { return Vec::new() };
        let mut out = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(
            "SELECT path FROM photos WHERE (path_key = ?1 OR (path_key >= ?2 AND path_key < ?3)) AND file_hash = ?4",
        ) {
            if let Ok(rows) = stmt.query_map(params![branch, prefix, upper, hash], |r| r.get::<_, String>(0)) {
                out = rows.filter_map(|r| r.ok()).collect();
            }
        }
        out
    }

    /// Remove every cached photo in or under `folder` (a branch).
    pub fn clear_branch(&self, folder: &Path) -> usize {
        let branch = path_key(folder);
        let Some((prefix, upper)) = branch_sql_range(&branch) else { return 0 };
        let removed = self
            .conn
            .execute(
                "DELETE FROM photos WHERE path_key = ?1 OR (path_key >= ?2 AND path_key < ?3)",
                params![branch, prefix, upper],
            )
            .unwrap_or(0);
        if removed > 0 {
            self.gc_thumbs();
        }
        removed
    }

    /// Entering a folder: drop rows for files that were in this
    /// folder but no longer exist there (present = the image paths
    /// the folder actually contains now). Only rows under the branch
    /// are read (indexed prefix range).
    #[allow(dead_code)]
    pub fn prune_missing_in_folder(&self, folder: &Path, present: &HashSet<PathBuf>) -> usize {
        let branch = norm_key(&folder.display().to_string());
        let present_keys: HashSet<String> = present.iter().map(|p| path_key(p)).collect();
        let Some((prefix, upper)) = branch_sql_range(&branch) else { return 0 };
        let mut removed = 0usize;
        for p in self.paths_under(&branch, &prefix, &upper) {
            let key = norm_key(&p);
            let parent = Path::new(&p).parent().map(|x| norm_key(&x.display().to_string())).unwrap_or_default();
            if parent == branch && !present_keys.contains(&key) {
                removed += self.conn.execute("DELETE FROM photos WHERE path = ?1", params![p]).unwrap_or(0);
            }
        }
        if removed > 0 {
            self.gc_thumbs();
        }
        removed
    }

    /// Entering a folder: drop rows for files under it — subfolders
    /// included, even a subfolder deleted entirely — that no longer
    /// exist. Scoped to the entered branch, whose root the caller
    /// has just listed, so drives that are not connected are never
    /// touched (their folders cannot be entered). This is the
    /// guarantee the direct-folder prune above could not give: rows
    /// for a deleted subfolder (its parent folder is gone, so a
    /// whole-database sweep must keep them) are removed here.
    pub fn prune_missing_under(&self, root: &Path) -> usize {
        if !root.exists() {
            return 0;
        }
        let branch = path_key(root);
        let Some((prefix, upper)) = branch_sql_range(&branch) else { return 0 };
        let mut removed = 0usize;
        for p in self.paths_under(&branch, &prefix, &upper) {
            if !Path::new(&p).exists() {
                removed += self.conn.execute("DELETE FROM photos WHERE path = ?1", params![p]).unwrap_or(0);
            }
        }
        if removed > 0 {
            self.gc_thumbs();
        }
        removed
    }

    /// Whole-database sweep for files deleted outside the app:
    /// drop a row only when the file is gone but its folder is
    /// still there. Rows whose folder is missing too (a drive that
    /// is not connected, a folder since deleted) are kept —
    /// entering the parent folder removes those with
    /// `prune_missing_under`, and a reconnected drive finds its
    /// cached thumbnails intact.
    pub fn prune_missing_files(&self) -> usize {
        let mut removed = 0usize;
        for p in self.all_paths() {
            let path = Path::new(&p);
            if !path.exists() && path.parent().map(|par| par.exists()).unwrap_or(false) {
                removed += self.conn.execute("DELETE FROM photos WHERE path = ?1", params![p]).unwrap_or(0);
            }
        }
        if removed > 0 {
            self.gc_thumbs();
        }
        removed
    }

    /// Exclude a branch from the cache: remember the exclusion and
    /// remove every cached photo in/under it.
    pub fn exclude_folder(&mut self, folder: &Path) -> Result<usize, String> {
        let display = folder.display().to_string();
        self.conn
            .execute("INSERT OR IGNORE INTO excluded_folders(path) VALUES(?1)", params![display])
            .map_err(|e| e.to_string())?;
        let key = path_key(folder);
        if !self.exclusions.contains(&key) {
            self.exclusions.push(key);
        }
        Ok(self.clear_branch(folder))
    }

    pub fn include_folder(&mut self, folder: &Path) -> bool {
        let key = path_key(folder);
        let n = self
            .conn
            .execute("DELETE FROM excluded_folders WHERE path = ?1", params![folder.display().to_string()])
            .unwrap_or(0);
        self.exclusions.retain(|k| k != &key);
        n > 0
    }

    pub fn is_excluded(&self, path: &Path) -> bool {
        let key = path_key(path);
        self.exclusions.iter().any(|b| is_same_or_under(&key, b))
    }

    pub fn excluded_folders(&self) -> Vec<PathBuf> {
        let mut stmt = match self.conn.prepare("SELECT path FROM excluded_folders ORDER BY path") {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = match stmt.query_map([], |r| r.get::<_, String>(0)) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };
        rows.filter_map(|r| r.ok()).map(PathBuf::from).collect()
    }

    /// Re-point a cloned row's description at the sidecar now
    /// beside `new` (read fresh, so its stamp and scores are the
    /// travelling file's). A description that came from a sidecar
    /// which did not travel is cleared rather than left pointing
    /// at the old folder's text.
    fn refresh_desc_origin(e: &mut CachedPhoto, new: &Path) {
        let had_sidecar = !e.description_path.is_empty();
        match crate::descriptions::read_sidecar(new) {
            Some(info) => {
                e.description_path = info.path.display().to_string();
                e.description_nanos = info.modified_nanos;
                e.description_size = info.size;
                e.description = info.text;
                e.blurry = info.blurry;
                e.subjectless = info.subjectless;
            }
            None => {
                if had_sidecar {
                    e.description_path.clear();
                    e.description_nanos = 0;
                    e.description_size = 0;
                    e.description.clear();
                    e.blurry = None;
                    e.subjectless = None;
                }
            }
        }
    }

    /// A file moved/renamed: its row follows it, keeping the cached
    /// thumbnail unless the file's stamps changed in transit.
    pub fn rename_path(&self, old: &Path, new: &Path) -> bool {
        let Some(mut e) = self.get(old) else { return false };
        let stamp_changed = match fs_stamp(new) {
            Some((nanos, size)) => nanos != e.modified_nanos || size != e.file_size,
            // Destination not stat-able (should not happen after a
            // successful move): keep the row and its thumbnail.
            None => false,
        };
        // The hash decides when we have one: identical content keeps
        // its thumbnail even if the move/copy refreshed the stamps,
        // and different content rebuilds even if they did not.
        let changed = if e.file_hash.len() == 64 {
            match file_hash_hex(new) {
                Some(h) => h != e.file_hash,
                None => stamp_changed,
            }
        } else {
            stamp_changed
        };
        let old_hash = e.file_hash.clone();
        e.path = new.display().to_string();
        e.filename = new.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        e.folder = new.parent().map(|p| p.display().to_string()).unwrap_or_default();
        if let Some((nanos, size)) = fs_stamp(new) {
            e.modified_nanos = nanos;
            e.modified_secs = nanos / 1_000_000_000;
            e.file_size = size;
        }
        Self::refresh_desc_origin(&mut e, new);
        // put_metadata clears the inline thumbnail, so only use it when
        // the content changed; otherwise update the identity columns
        // and keep the thumbnail (shared by hash, so it is unchanged).
        if changed {
            let _ = self.put_metadata(&e);
            if e.path != old.display().to_string() {
                let _ = self.remove(old);
            }
            self.gc_thumb_for_hash(&old_hash);
        } else {
            let _ = self.conn.execute(
                "UPDATE photos SET path=?1, path_key=?2, filename=?3, folder=?4, modified_nanos=?5, modified_secs=?6, file_size=?7, description_path=?8, description_nanos=?9, description_size=?10, description=?11, blurry=?12, subjectless=?13 WHERE path=?14",
                params![
                    e.path, norm_key(&e.path), e.filename, e.folder, e.modified_nanos, e.modified_secs, e.file_size,
                    e.description_path, e.description_nanos, e.description_size, e.description,
                    e.blurry, e.subjectless, old.display().to_string()
                ],
            );
        }
        true
    }

    /// A whole folder moved/renamed: every row under the old branch
    /// gets the new prefix (thumbnails stay — the files only moved).
    /// Only rows under the old branch are read (indexed prefix range);
    /// hashes do not change, so shared thumbnails are untouched.
    pub fn rename_branch(&self, old: &Path, new: &Path) -> usize {
        let old_key = norm_key(&old.display().to_string());
        let new_display = new.display().to_string().trim_end_matches(['\\', '/']).to_string();
        let Some((prefix, upper)) = branch_sql_range(&old_key) else { return 0 };
        let rows: Vec<(String, String)> = {
            let mut out = Vec::new();
            if let Ok(mut stmt) = self.conn.prepare(
                "SELECT path, COALESCE(path_key, '') FROM photos WHERE path_key = ?1 OR (path_key >= ?2 AND path_key < ?3)",
            ) {
                if let Ok(q) = stmt.query_map(params![old_key, prefix, upper], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                }) {
                    out = q.filter_map(|r| r.ok()).collect();
                }
            }
            out
        };
        let mut moved = 0usize;
        for (p, stored_key) in rows {
            let key = if stored_key.is_empty() { norm_key(&p) } else { stored_key };
            if !is_same_or_under(&key, &old_key) {
                continue;
            }
            // Same length: norm_key only changed case/separators and
            // trailing separators, which the stored path shares here
            // well enough to slice the remainder off.
            let rest = if key.len() >= old_key.len() { &p[old_key.len().min(p.len())..] } else { "" };
            let np = format!("{}{}", new_display, rest);
            let npath = PathBuf::from(&np);
            let filename = npath.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            let folder = npath.parent().map(|x| x.display().to_string()).unwrap_or_default();
            moved += self
                .conn
                .execute(
                    "UPDATE photos SET path=?1, path_key=?2, filename=?3, folder=?4 WHERE path=?5",
                    params![np, norm_key(&np), filename, folder, p],
                )
                .unwrap_or(0);
        }
        moved
    }

    /// A file copied/duplicated: clone the source row (thumbnail
    /// included — the content is identical) onto the new path,
    /// re-stamped from the copy.
    pub fn duplicate_entry(&self, src: &Path, dst: &Path) -> bool {
        let Some(mut e) = self.get(src) else { return false };
        let thumb = self.thumbnail_jpeg(src);
        e.path = dst.display().to_string();
        e.filename = dst.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        e.folder = dst.parent().map(|p| p.display().to_string()).unwrap_or_default();
        if let Some((nanos, size)) = fs_stamp(dst) {
            e.modified_nanos = nanos;
            e.modified_secs = nanos / 1_000_000_000;
            e.file_size = size;
        }
        Self::refresh_desc_origin(&mut e, dst);
        if self.put_metadata(&e).is_err() {
            return false;
        }
        if let Some(t) = thumb {
            let _ = self.put_thumbnail(dst, &t);
        }
        true
    }

    /// Per-folder direct photo counts (the maintenance tree input).
    pub fn folder_counts(&self) -> Vec<(PathBuf, i64)> {
        let mut stmt = match self.conn.prepare("SELECT folder, COUNT(*) FROM photos GROUP BY folder ORDER BY folder") {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = match stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };
        rows.filter_map(|r| r.ok())
            .map(|(f, n)| (PathBuf::from(f), n))
            .collect()
    }

    /// Query the database itself for photos matching the
    /// structured parts of a [`crate::search::SearchFilter`]:
    /// dates, sizes, dimensions, extensions, place names, GPS
    /// box/radius prefilter, quality scores and description
    /// presence all become SQL `WHERE` clauses here, so a caller
    /// (the CLI/MCP search that CoraCortex drives) asks the
    /// stored rows instead of re-reading every file. The full
    /// filter — plain search words, exact radius, people, folder
    /// scope — is then applied in Rust by the caller via
    /// `SearchRecord::from_cached`, which is the single matcher
    /// every interface shares. Returns rows in no particular
    /// order; callers sort with `search::compare_records`.
    pub fn query_photos(&self, filter: &crate::search::SearchFilter) -> Result<Vec<CachedPhoto>, String> {
        let mut clauses: Vec<String> = Vec::new();
        // Bound `rusqlite::types::Value`s, pushed in clause order.
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        macro_rules! push_clause {
            ($clause:expr, $v:expr) => {{
                clauses.push(($clause).to_string());
                values.push($v);
            }};
        }
        if !filter.extensions.is_empty() {
            let mut ors = Vec::new();
            for ext in &filter.extensions {
                let ext = ext.trim().trim_start_matches('.').to_lowercase();
                if ext.is_empty() || !ext.chars().all(|c| c.is_ascii_alphanumeric()) { continue; }
                ors.push("LOWER(filename) LIKE ?".to_string());
                values.push(rusqlite::types::Value::Text(format!("%.{}", ext)));
            }
            if !ors.is_empty() {
                clauses.push(format!("({})", ors.join(" OR ")));
            }
        }
        if let Some(v) = filter.taken_from { push_clause!("taken_secs > 0 AND taken_secs >= ?", v.into()); }
        if let Some(v) = filter.taken_to {
            if filter.taken_from.is_none() { clauses.push("taken_secs > 0".to_string()); }
            push_clause!("taken_secs <= ?", v.into());
        }
        if let Some(v) = filter.modified_from { push_clause!("modified_secs >= ?", v.into()); }
        if let Some(v) = filter.modified_to { push_clause!("modified_secs <= ?", v.into()); }
        if let Some(v) = filter.min_size { push_clause!("file_size >= ?", v.into()); }
        if let Some(v) = filter.max_size { push_clause!("file_size <= ?", v.into()); }
        if let Some(v) = filter.min_width { push_clause!("width >= ?", v.into()); }
        if let Some(v) = filter.max_width { push_clause!("width <= ?", v.into()); }
        if let Some(v) = filter.min_height { push_clause!("height >= ?", v.into()); }
        if let Some(v) = filter.max_height { push_clause!("height <= ?", v.into()); }
        let like = |col: &str, want: &str, clauses: &mut Vec<String>, values: &mut Vec<rusqlite::types::Value>| {
            let esc = want.trim().to_lowercase().replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            clauses.push(format!("LOWER(COALESCE({},'')) LIKE ? ESCAPE '\\'", col));
            values.push(rusqlite::types::Value::Text(format!("%{}%", esc)));
        };
        if let Some(w) = &filter.city { like("city", w, &mut clauses, &mut values); }
        if let Some(w) = &filter.province { like("province", w, &mut clauses, &mut values); }
        if let Some(w) = &filter.country { like("country", w, &mut clauses, &mut values); }
        if let Some(w) = &filter.place {
            let esc = w.trim().to_lowercase().replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            clauses.push("(LOWER(COALESCE(city,'')) LIKE ? ESCAPE '\\' OR LOWER(COALESCE(province,'')) LIKE ? ESCAPE '\\' OR LOWER(COALESCE(country,'')) LIKE ? ESCAPE '\\')".to_string());
            for _ in 0..3 { values.push(rusqlite::types::Value::Text(format!("%{}%", esc))); }
        }
        if filter.has_gps == Some(true) {
            clauses.push("lat IS NOT NULL AND lon IS NOT NULL".to_string());
        } else if filter.has_gps == Some(false) {
            clauses.push("(lat IS NULL OR lon IS NULL)".to_string());
        }
        // GPS box, or an approximate box around a radius centre
        // (the exact haversine test runs in Rust afterwards).
        let (mut min_lat, mut min_lon, mut max_lat, mut max_lon) =
            filter.bbox.unwrap_or((f64::NEG_INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::INFINITY));
        if let (Some(cla), Some(clo), Some(radius)) = (filter.centre_lat, filter.centre_lon, filter.radius_km) {
            let d_lat = radius / 111.32;
            let cos = cla.to_radians().cos().abs().max(0.01);
            let d_lon = radius / (111.32 * cos);
            min_lat = min_lat.max(cla - d_lat);
            max_lat = max_lat.min(cla + d_lat);
            min_lon = min_lon.max(clo - d_lon);
            max_lon = max_lon.min(clo + d_lon);
        }
        if min_lat.is_finite() || max_lat.is_finite() || min_lon.is_finite() || max_lon.is_finite() {
            if min_lat.is_finite() { push_clause!("lat >= ?", min_lat.into()); }
            if max_lat.is_finite() { push_clause!("lat <= ?", max_lat.into()); }
            if min_lon.is_finite() { push_clause!("lon >= ?", min_lon.into()); }
            if max_lon.is_finite() { push_clause!("lon <= ?", max_lon.into()); }
        }
        if let Some(v) = filter.blurry_min { push_clause!("blurry IS NOT NULL AND blurry >= ?", v.into()); }
        if let Some(v) = filter.subjectless_min { push_clause!("subjectless IS NOT NULL AND subjectless >= ?", v.into()); }
        match filter.has_description {
            Some(true) => clauses.push("TRIM(COALESCE(description,'')) <> ''".to_string()),
            Some(false) => clauses.push("TRIM(COALESCE(description,'')) = ''".to_string()),
            None => {}
        }
        match filter.orientation.as_deref() {
            Some("portrait") => clauses.push("height > width".to_string()),
            Some("landscape") => clauses.push("width > height".to_string()),
            Some("square") => clauses.push("width = height AND width > 0".to_string()),
            _ => {}
        }
        let where_sql = if clauses.is_empty() { String::new() } else { format!(" WHERE {}", clauses.join(" AND ")) };
        let sql = format!("SELECT {} FROM photos{}", Self::SELECT_COLS, where_sql);
        let mut stmt = self.conn.prepare(&sql).map_err(|e| format!("search query: {e}"))?;
        let refs: Vec<&dyn rusqlite::ToSql> = values.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        let rows = stmt.query_map(refs.as_slice(), Self::row_to_cached)
            .map_err(|e| format!("search query: {e}"))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    /// Compact the database file (SQLite VACUUM): reclaims the space
    /// of removed rows/thumbnails. Returns (bytes before, after).
    pub fn compact(&self) -> Result<(u64, u64), String> {
        let before = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        // Drop unreferenced shared thumbnails first so VACUUM can
        // reclaim their pages too.
        let _ = self.gc_thumbs();
        self.conn.execute_batch("VACUUM").map_err(|e| format!("compact: {}", e))?;
        let after = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        Ok((before, after))
    }

    /// Clear everything (the maintenance window's nuclear option).
    pub fn clear_all(&self) -> usize {
        let n = self.conn.execute("DELETE FROM photos", []).unwrap_or(0);
        let _ = self.conn.execute("DELETE FROM thumbs", []);
        n
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The per-user app-data folder for this app (`…/thundercraft`):
/// where the database lives by default and where the
/// database-location choice is remembered.
pub fn app_data_dir() -> PathBuf {
    match dirs::data_dir() {
        Some(d) => d.join("thundercraft"),
        None => std::env::temp_dir().join("thundercraft"),
    }
}

/// The database path with no overrides at all: app data folder +
/// `photo_cache.db`. This is the "default" the Cache Maintenance
/// window's reset button returns to.
pub fn app_data_db_path() -> PathBuf {
    #[cfg(test)]
    {
        return std::env::temp_dir().join("thundercraft-cache-test").join("photos.db");
    }
    #[allow(unreachable_code)]
    app_data_dir().join("photo_cache.db")
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|x| x.to_path_buf()))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
}

/// Portable-mode hook for a later portable build: when a marker
/// file `thundercraft-portable.txt` sits next to the executable
/// (or `THUNDERCRAFT_PORTABLE` is set to something other than
/// "0"), the database lives in `thundercraft/photo_cache.db`
/// beside the executable instead of in app data, so the whole
/// app folder can be carried on a stick. Nothing creates the
/// marker yet — this only reserves the location so supporting
/// portable later needs no redesign.
pub fn portable_db_path() -> Option<PathBuf> {
    let portable_env = std::env::var("THUNDERCRAFT_PORTABLE")
        .map(|v| !v.trim().is_empty() && v.trim() != "0")
        .unwrap_or(false);
    let dir = exe_dir();
    if portable_env || dir.join("thundercraft-portable.txt").exists() {
        Some(dir.join("thundercraft").join("photo_cache.db"))
    } else {
        None
    }
}

/// Where the chosen database location is remembered: a one-line
/// text file (`cache-location.txt`) holding the database path,
/// in the portable folder when portable, else in app data.
pub fn database_location_file() -> PathBuf {
    match portable_db_path() {
        Some(p) => p.parent().map(|x| x.join("cache-location.txt")).unwrap_or_else(|| PathBuf::from("cache-location.txt")),
        None => app_data_dir().join("cache-location.txt"),
    }
}

fn read_location_file(file: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(file).ok()?;
    let first = text.lines().find(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))?;
    let p = first.trim();
    if p.is_empty() { None } else { Some(PathBuf::from(p)) }
}

fn write_location_file(file: &Path, path: Option<&Path>) -> Result<(), String> {
    match path {
        Some(p) => {
            if let Some(par) = file.parent() {
                if !par.as_os_str().is_empty() {
                    fs::create_dir_all(par).map_err(|e| format!("database location folder: {}", e))?;
                }
            }
            fs::write(file, format!("{}\n", p.display())).map_err(|e| format!("save database location: {}", e))
        }
        None => {
            let _ = fs::remove_file(file);
            Ok(())
        }
    }
}

/// The database path the user last chose in Cache Maintenance
/// (if any), from the location file.
pub fn configured_database_path() -> Option<PathBuf> {
    read_location_file(&database_location_file())
}

/// Remember (or, with `None`, forget) the user's database
/// location choice. Returns the path that will be used next
/// start. The live switch to the new database is the caller's
/// job (see the Cache Maintenance window).
pub fn set_configured_database_path(path: Option<&Path>) -> Result<PathBuf, String> {
    write_location_file(&database_location_file(), path)?;
    Ok(match path {
        Some(p) => p.to_path_buf(),
        None => default_db_path(),
    })
}

/// Pure precedence for `default_db_path` (split out for tests):
/// environment override, then a portable folder, then the
/// user's saved choice, then the app-data default.
fn resolve_db_path(
    env_override: Option<String>,
    portable: Option<PathBuf>,
    configured: Option<PathBuf>,
    app_data: PathBuf,
) -> PathBuf {
    if let Some(p) = env_override {
        if !p.trim().is_empty() {
            return PathBuf::from(p.trim());
        }
    }
    if let Some(p) = portable {
        // A saved choice made *inside* portable mode still wins
        // within it; the app-data choice is not read there.
        return configured.unwrap_or(p);
    }
    configured.unwrap_or(app_data)
}

/// The database file to open at startup. Precedence:
/// `THUNDERCRAFT_CACHE_DB` environment variable, then portable
/// mode (marker next to the executable), then the location the
/// user chose in Cache Maintenance, then the app-data default
/// (`thundercraft/photo_cache.db` in the per-user app-data
/// folder) — so the location is changeable now and portable
/// later without touching call sites.
pub fn default_db_path() -> PathBuf {
    #[cfg(test)]
    {
        if let Ok(p) = std::env::var("THUNDERCRAFT_CACHE_DB") {
            if !p.trim().is_empty() {
                return PathBuf::from(p);
            }
        }
        return std::env::temp_dir().join("thundercraft-cache-test").join("photos.db");
    }
    #[allow(unreachable_code)]
    resolve_db_path(
        std::env::var("THUNDERCRAFT_CACHE_DB").ok(),
        portable_db_path(),
        configured_database_path(),
        app_data_db_path(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "thundercraft-cache-test-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir.join("photos.db")
    }

    #[test]
    fn library_plan_storage_survives_reopen_and_can_be_pruned() {
        let db = temp_db("library-plan");
        let cache = PhotoCache::open_at(db.clone()).unwrap();
        cache.save_library_plan("sync-test", "sync", "C:\\Photos|D:\\Photos", "{\"kind\":\"sync\"}")
            .unwrap();
        drop(cache);

        let reopened = PhotoCache::open_at(db.clone()).unwrap();
        let (_, _, payload) = reopened.load_library_plan("sync-test").unwrap().unwrap();
        assert_eq!(payload, "{\"kind\":\"sync\"}");
        assert!(reopened.delete_library_plan("sync-test").unwrap());
        assert!(reopened.load_library_plan("sync-test").unwrap().is_none());
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn library_relationship_snapshot_and_exact_hash_storage_survives_reopen() {
        let db = temp_db("library-v4");
        let cache = PhotoCache::open_at(db.clone()).unwrap();
        let primary = Path::new(r"C:\Photos");
        let backup = Path::new(r"F:\Photos");
        cache.upsert_library_root(primary, "serial:AAAAAAAA", "primary").unwrap();
        cache.upsert_library_root(backup, "serial:BBBBBBBB", "backup").unwrap();
        cache.upsert_backup_link(primary, backup, "primary-backup").unwrap();
        cache.protect_library_folder(&Path::new(r"C:\Photos\Photos to Print")).unwrap();

        let snapshot = cache.create_library_snapshot("test-scope").unwrap();
        let hash = "0123456789abcdef".repeat(4);
        cache.save_library_observation(snapshot, &LibraryObservation {
            snapshot_id: snapshot,
            root_key: norm_key(r"C:\Photos"),
            relative_path: r"2002\a.jpg".replace('\\', "\\").to_lowercase(),
            kind: "photo".to_string(),
            file_hash: hash.clone(),
            file_size: 1234,
            modified_nanos: 5678,
        }).unwrap();
        cache.save_library_observation(snapshot, &LibraryObservation {
            snapshot_id: snapshot,
            root_key: norm_key(r"F:\Photos"),
            relative_path: r"2002\a.jpg".replace('\\', "\\").to_lowercase(),
            kind: "photo".to_string(),
            file_hash: hash,
            file_size: 1234,
            modified_nanos: 5678,
        }).unwrap();
        drop(cache);

        let reopened = PhotoCache::open_at(db.clone()).unwrap();
        assert_eq!(reopened.library_roots().unwrap().len(), 2);
        assert_eq!(reopened.backup_links().unwrap().len(), 1);
        assert!(reopened.is_library_folder_protected(&primary.join("Photos to Print")));
        let snapshot = reopened.latest_library_snapshot("test-scope").unwrap().unwrap();
        assert_eq!(reopened.library_observations(snapshot.id).unwrap().len(), 2);
        assert_eq!(reopened.exact_hash_groups(snapshot.id).unwrap().len(), 1);
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    fn sample(path: &str) -> CachedPhoto {
        let p = Path::new(path);
        CachedPhoto {
            path: path.to_string(),
            filename: p.file_name().unwrap().to_string_lossy().to_string(),
            folder: p.parent().unwrap().display().to_string(),
            width: 800,
            height: 600,
            taken_secs: 1_700_000_000,
            modified_secs: 1_700_000_100,
            modified_nanos: 1_700_000_100_000_000_000,
            file_size: 12345,
            iso: Some(200),
            orientation: 6,
            lat: Some(43.6532),
            lon: Some(-79.3832),
            alt: Some(76.5),
            city: "Toronto".to_string(),
            province: "Ontario".to_string(),
            country: "Canada".to_string(),
            description: "Downtown".to_string(),
            description_path: String::new(),
            description_nanos: 0,
            description_size: 0,
            blurry: None,
            subjectless: None,
            people: String::new(),
            file_hash: "0123456789abcdef".to_string(),
            meta_kv: meta_kv_encode(&HashMap::from([("exif:iso".to_string(), "200".to_string())])),
        }
    }

    #[test]
    fn metadata_and_thumbnail_roundtrip_and_freshness() {
        let file = std::env::temp_dir().join(format!("thundercraft-cache-file-{}.jpg", std::process::id()));
        fs::write(&file, b"fake jpeg bytes").unwrap();
        let db = temp_db("roundtrip");
        let cache = PhotoCache::open_at(db.clone()).unwrap();
        let mut e = sample(&file.display().to_string());
        let (nanos, size) = fs_stamp(&file).unwrap();
        e.modified_nanos = nanos;
        e.file_size = size;
        e.file_hash = file_hash_hex(&file).expect("hash of written file");
        cache.put_metadata(&e).unwrap();
        cache.put_thumbnail(&file, b"THUMBJPEG").unwrap();

        let got = cache.get(&file).expect("row present");
        assert_eq!(got.filename, e.filename);
        assert_eq!(got.width, 800);
        assert_eq!(got.iso, Some(200));
        assert_eq!(got.orientation, 6);
        assert_eq!(got.lat, Some(43.6532));
        assert_eq!(got.city, "Toronto");
        assert_eq!(got.blurry, None, "AI fields stay unknown this pass");
        assert_eq!(cache.thumbnail_jpeg(&file).unwrap(), b"THUMBJPEG");
        assert!(got.is_fresh_for(&file), "unchanged file is fresh");
        assert_eq!(meta_kv_decode(&got.meta_kv).get("exif:iso").map(String::as_str), Some("200"));

        // Rewrite the file (same size, different bytes, later mtime):
        // the entry must now read stale so the thumb is rebuilt.
        std::thread::sleep(std::time::Duration::from_millis(35));
        fs::write(&file, b"FAKE JPEG BYTES").unwrap();
        assert!(!got.is_fresh_for(&file), "edited file must not read fresh");
        let _ = fs::remove_file(&file);
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn description_and_scores_roundtrip_and_update_keeps_thumbnail() {
        let dir = std::env::temp_dir().join(format!("thundercraft-desc-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("IMG_0001.jpg");
        fs::write(&file, b"fake jpeg bytes").unwrap();
        let sidecar = dir.join("IMG_0001.txt");
        fs::write(&sidecar, "**Blurry Photo**-9\n\nA soft shot.").unwrap();
        let db = temp_db("descs");
        let cache = PhotoCache::open_at(db.clone()).unwrap();
        let mut e = sample(&file.display().to_string());
        let info = crate::descriptions::read_sidecar(&file).expect("sidecar");
        e.description = info.text.clone();
        e.description_path = info.path.display().to_string();
        e.description_nanos = info.modified_nanos;
        e.description_size = info.size;
        e.blurry = info.blurry;
        e.subjectless = info.subjectless;
        cache.put_metadata(&e).unwrap();
        cache.put_thumbnail(&file, b"THUMBJPEG").unwrap();

        let got = cache.get(&file).expect("row present");
        assert_eq!(got.blurry, Some(9));
        assert_eq!(got.subjectless, None);
        assert!(got.description.contains("A soft shot."));
        assert_eq!(got.description_path, sidecar.display().to_string());
        assert_eq!(got.description_nanos, info.modified_nanos);
        assert_eq!(got.description_size, info.size);

        // A regenerated sidecar (same photo, new text): the stamp
        // differs and update_description refreshes the row without
        // dropping the cached thumbnail.
        std::thread::sleep(std::time::Duration::from_millis(35));
        fs::write(&sidecar, "**Subjectless Photo**-7\n\nNothing discernible.").unwrap();
        let info2 = crate::descriptions::read_sidecar(&file).expect("sidecar v2");
        assert_ne!(info2.modified_nanos, info.modified_nanos);
        cache
            .update_description(&file, &info2.path.display().to_string(), info2.modified_nanos, info2.size, &info2.text, info2.blurry, info2.subjectless)
            .unwrap();
        let got2 = cache.get(&file).expect("row present");
        assert_eq!(got2.blurry, None);
        assert_eq!(got2.subjectless, Some(7));
        assert!(got2.description.contains("Nothing discernible."));
        assert_eq!(cache.thumbnail_jpeg(&file).unwrap(), b"THUMBJPEG", "thumbnail survives a description-only update");

        // An old (v1-shaped) database opened again keeps working:
        // the v2 columns are added in place, rows intact.
        drop(cache);
        let cache = PhotoCache::open_at(db.clone()).unwrap();
        let got3 = cache.get(&file).expect("row present after reopen");
        assert_eq!(got3.subjectless, Some(7));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn prune_missing_in_folder_only_touches_that_folder() {
        let db = temp_db("prune");
        let cache = PhotoCache::open_at(db.clone()).unwrap();
        let a = sample(r"C:\Photos\Holiday\a.jpg");
        let b = sample(r"C:\Photos\Holiday\b.jpg");
        let c = sample(r"C:\Photos\Other\c.jpg");
        for e in [&a, &b, &c] {
            cache.put_metadata(e).unwrap();
        }
        let present: HashSet<PathBuf> = [PathBuf::from(r"C:\Photos\Holiday\a.jpg")].into_iter().collect();
        let removed = cache.prune_missing_in_folder(Path::new(r"C:\Photos\Holiday"), &present);
        assert_eq!(removed, 1, "b.jpg no longer exists in Holiday");
        assert!(cache.get(Path::new(&a.path)).is_some());
        assert!(cache.get(Path::new(&b.path)).is_none());
        assert!(cache.get(Path::new(&c.path)).is_some(), "other folders untouched");
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn prune_sweeps_remove_deleted_files_and_deleted_folders_but_keep_offline_rows() {
        let dir = std::env::temp_dir().join(format!("thundercraft-prune2-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()));
        let root = dir.join("Camera Roll");
        let sub = root.join("Sub");
        let gone_dir = root.join("Deleted Folder");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&gone_dir).unwrap();
        let keep = root.join("keep.jpg");
        let gone_file = sub.join("gone.jpg");
        let gone_folder_file = gone_dir.join("gone2.jpg");
        for f in [&keep, &gone_file, &gone_folder_file] {
            fs::write(f, b"fake jpeg bytes").unwrap();
        }
        let db = temp_db("prune2");
        let cache = PhotoCache::open_at(db.clone()).unwrap();
        for f in [&keep, &gone_file, &gone_folder_file] {
            let mut e = sample(&f.display().to_string());
            let (nanos, size) = fs_stamp(f).unwrap();
            e.modified_nanos = nanos;
            e.file_size = size;
            cache.put_metadata(&e).unwrap();
            cache.put_thumbnail(f, b"THUMB").unwrap();
        }
        let offline = sample(r"Z:\OfflineDrive998\photo.jpg");
        cache.put_metadata(&offline).unwrap();

        // Deleted outside the app: one file in a surviving
        // subfolder, and a whole subfolder.
        fs::remove_file(&gone_file).unwrap();
        fs::remove_dir_all(&gone_dir).unwrap();

        // Whole-database sweep: only the file in the surviving
        // folder goes; the deleted-folder and offline rows stay.
        assert_eq!(cache.prune_missing_files(), 1, "deleted file in an existing folder");
        assert!(cache.get(&gone_folder_file).is_some(), "deleted folder kept for the scoped sweep");
        assert!(cache.get(Path::new(&offline.path)).is_some(), "unconnected drive kept");

        // Entering the parent folder: the deleted subfolder's row
        // (thumbnail included) goes too; keep + offline stay.
        assert_eq!(cache.prune_missing_under(&root), 1, "deleted subfolder under the opened folder");
        assert!(cache.get(&keep).is_some());
        assert!(cache.thumbnail_jpeg(&gone_folder_file).is_none());
        assert!(cache.get(Path::new(&offline.path)).is_some(), "outside the opened branch: untouched");

        // A root that does not exist prunes nothing.
        assert_eq!(cache.prune_missing_under(&gone_dir), 0);
        assert!(cache.get(Path::new(&offline.path)).is_some());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn exclude_branch_removes_rows_and_blocks_the_branch() {
        let db = temp_db("exclude");
        let mut cache = PhotoCache::open_at(db.clone()).unwrap();
        cache.put_metadata(&sample(r"C:\Photos\Temp\x.jpg")).unwrap();
        cache.put_metadata(&sample(r"C:\Photos\Temp\sub\y.jpg")).unwrap();
        cache.put_metadata(&sample(r"C:\Photos\Keep\z.jpg")).unwrap();
        assert!(!cache.is_excluded(Path::new(r"C:\Photos\Temp\x.jpg")));

        let removed = cache.exclude_folder(Path::new(r"C:\Photos\Temp")).unwrap();
        assert_eq!(removed, 2);
        assert!(cache.is_excluded(Path::new(r"C:\Photos\Temp\x.jpg")));
        assert!(cache.is_excluded(Path::new(r"c:\photos\temp\sub\y.jpg")), "case-insensitive, subfolders too");
        assert!(!cache.is_excluded(Path::new(r"C:\Photos\Keep\z.jpg")));
        assert!(cache.get(Path::new(r"C:\Photos\Keep\z.jpg")).is_some());
        assert!(cache.excluded_folders().iter().any(|p| p == Path::new(r"C:\Photos\Temp")));

        assert!(cache.include_folder(Path::new(r"C:\Photos\Temp")));
        assert!(!cache.is_excluded(Path::new(r"C:\Photos\Temp\x.jpg")));

        assert_eq!(cache.clear_branch(Path::new(r"C:\Photos")), 1);
        assert_eq!(cache.stats().photos, 0);
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn rename_file_branch_and_duplicate_follow_the_files() {
        let db = temp_db("rename");
        let cache = PhotoCache::open_at(db.clone()).unwrap();
        cache.put_metadata(&sample(r"C:\Photos\old\a.jpg")).unwrap();
        cache.put_metadata(&sample(r"C:\Photos\old\sub\b.jpg")).unwrap();
        cache.put_thumbnail(Path::new(r"C:\Photos\old\a.jpg"), b"THUMB").unwrap();

        // File rename keeps the row (and its thumbnail).
        assert!(cache.rename_path(Path::new(r"C:\Photos\old\a.jpg"), Path::new(r"C:\Photos\old\renamed.jpg")));
        assert!(cache.get(Path::new(r"C:\Photos\old\a.jpg")).is_none());
        assert_eq!(cache.thumbnail_jpeg(Path::new(r"C:\Photos\old\renamed.jpg")).unwrap(), b"THUMB");

        // Folder rename moves the whole branch prefix.
        let moved = cache.rename_branch(Path::new(r"C:\Photos\old"), Path::new(r"D:\Moved"));
        assert_eq!(moved, 2);
        assert!(cache.get(Path::new(r"D:\Moved\renamed.jpg")).is_some());
        assert!(cache.get(Path::new(r"D:\Moved\sub\b.jpg")).is_some());

        // Duplicate clones the row + thumbnail onto the copy.
        assert!(cache.duplicate_entry(Path::new(r"D:\Moved\renamed.jpg"), Path::new(r"D:\Moved\copy.jpg")));
        assert_eq!(cache.thumbnail_jpeg(Path::new(r"D:\Moved\copy.jpg")).unwrap(), b"THUMB");
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn compact_reclaims_space_from_removed_thumbnails() {
        let db = temp_db("compact");
        let cache = PhotoCache::open_at(db.clone()).unwrap();
        let e = sample(r"C:\Photos\big.jpg");
        cache.put_metadata(&e).unwrap();
        cache.put_thumbnail(Path::new(&e.path), &vec![7u8; 300_000]).unwrap();
        let big = fs::metadata(&db).unwrap().len();
        assert!(big > 300_000, "blob stored, db is {big}");
        cache.remove(Path::new(&e.path));
        let (before, after) = cache.compact().unwrap();
        assert!(after < before, "VACUUM shrinks the file ({before} -> {after})");
        assert_eq!(cache.stats().photos, 0);
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn sha256_matches_known_vectors() {
        let dir = std::env::temp_dir().join(format!("thundercraft-sha-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("abc.bin");
        fs::write(&f, b"abc").unwrap();
        assert_eq!(
            file_hash_hex(&f).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "SHA-256(\"abc\") test vector"
        );
        fs::write(&f, b"").unwrap();
        assert_eq!(
            file_hash_hex(&f).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "SHA-256(\"\") test vector"
        );
        // Multi-block + padding edge: 56-byte message (FIPS example).
        fs::write(&f, b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq").unwrap();
        assert_eq!(
            file_hash_hex(&f).unwrap(),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Padding/block boundaries around 55..65 and 119..129 bytes,
        // plus a 200,000-byte file (several 64 KiB streamed reads):
        // the person's hash must catch a silent edit in a real photo
        // and serve a later duplicate finder, so every length hashes
        // exactly like reference SHA-256 of "a" repeated (computed
        // independently with Python hashlib).
        for (n, want) in [
            (55usize, "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318"),
            (56, "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a"),
            (57, "f13b2d724659eb3bf47f2dd6af1accc87b81f09f59f2b75e5c0bed6589dfe8c6"),
            (63, "7d3e74a05d7db15bce4ad9ec0658ea98e3f06eeecf16b4c6fff2da457ddc2f34"),
            (64, "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb"),
            (65, "635361c48bb9eab14198e76ea8ab7f1a41685d6ad62aa9146d301d4f17eb0ae0"),
            (119, "31eba51c313a5c08226adf18d4a359cfdfd8d2e816b13f4af952f7ea6584dcfb"),
            (120, "2f3d335432c70b580af0e8e1b3674a7c020d683aa5f73aaaedfdc55af904c21c"),
            (127, "c57e9278af78fa3cab38667bef4ce29d783787a2f731d4e12200270f0c32320a"),
            (128, "6836cf13bac400e9105071cd6af47084dfacad4e5e302c94bfed24e013afb73e"),
            (129, "c12cb024a2e5551cca0e08fce8f1c5e314555cc3fef6329ee994a3db752166ae"),
            (1000, "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"),
            (200000, "2287d207f24a941ff3b56c04c8a25ad56b63e3023207b3bb5b4ac0c9869d74be"),
        ] {
            fs::write(&f, vec![b'a'; n]).unwrap();
            assert_eq!(file_hash_hex(&f).unwrap(), want, "SHA-256 of {n} x 'a'");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stamp_preserving_edit_is_caught_by_the_hash() {
        let dir = std::env::temp_dir().join(format!("thundercraft-stamp-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("photo.jpg");
        fs::write(&f, b"same-size-content-A").unwrap();
        let (nanos, size) = fs_stamp(&f).unwrap();
        let mut e = sample(&f.display().to_string());
        e.modified_nanos = nanos;
        e.file_size = size;
        e.file_hash = file_hash_hex(&f).unwrap();
        assert!(e.is_fresh_for(&f), "unchanged file is fresh");
        // Same size, different bytes — and pretend the tool kept
        // the original stamps (that is the point of the hash):
        fs::write(&f, b"same-size-content-B").unwrap();
        let (nanos2, size2) = fs_stamp(&f).unwrap();
        e.modified_nanos = nanos2;
        e.file_size = size2;
        assert!(!e.is_fresh_for(&f), "content change under identical stamps must read stale");
        fs::write(&f, b"same-size-content-A").unwrap();
        let (nanos3, size3) = fs_stamp(&f).unwrap();
        e.modified_nanos = nanos3;
        e.file_size = size3;
        assert!(e.is_fresh_for(&f), "identical bytes hash identical again");
        // A legacy short (pre-SHA-256) hash never reads fresh, so
        // the row is rebuilt once with a full hash.
        e.file_hash = "0123456789abcdef".to_string();
        assert!(!e.is_fresh_for(&f));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stamp_only_freshness_is_cheap_and_hash_check_stays_available() {
        // The folder listing/thumbnail lookup use stamp-only
        // freshness so opening a folder never hashes whole files
        // on the spot; the full hash check still exists for the
        // background loader's verification pass.
        let dir = std::env::temp_dir().join(format!("thundercraft-stamponly-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("photo.jpg");
        fs::write(&f, b"content-A-bytes").unwrap();
        let (nanos, size) = fs_stamp(&f).unwrap();
        let mut e = sample(&f.display().to_string());
        e.modified_nanos = nanos;
        e.file_size = size;
        e.file_hash = "0".repeat(64); // hash of something else entirely
        assert!(e.is_stamp_fresh_for(&f), "stamps match: cheap check passes without reading the file");
        assert!(!e.is_fresh_for(&f), "full-hash check still catches the content mismatch");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn database_path_precedence_and_location_file() {
        let appdata = PathBuf::from(r"C:\Users\user\AppData\Roaming\thundercraft\photo_cache.db");
        let portable = PathBuf::from(r"E:\Apps\thundercraft\photo_cache.db");
        let chosen = PathBuf::from(r"D:\PhotoCache\photo_cache.db");
        assert_eq!(
            resolve_db_path(Some(r"D:\Env\photo_cache.db".to_string()), Some(portable.clone()), Some(chosen.clone()), appdata.clone()),
            PathBuf::from(r"D:\Env\photo_cache.db"),
            "environment override wins over everything"
        );
        assert_eq!(
            resolve_db_path(None, Some(portable.clone()), None, appdata.clone()),
            portable,
            "portable folder next when no choice was saved inside it"
        );
        assert_eq!(
            resolve_db_path(None, None, Some(chosen.clone()), appdata.clone()),
            chosen,
            "the user's saved location wins over the app-data default"
        );
        assert_eq!(resolve_db_path(None, None, None, appdata.clone()), appdata, "app-data default last");

        // The location file round-trips (temp file, never the real one).
        let dir = std::env::temp_dir().join(format!("thundercraft-loc-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sub").join("cache-location.txt");
        assert!(read_location_file(&file).is_none());
        write_location_file(&file, Some(Path::new(r"D:\PhotoCache\photo_cache.db"))).unwrap();
        assert_eq!(read_location_file(&file), Some(PathBuf::from(r"D:\PhotoCache\photo_cache.db")));
        write_location_file(&file, None).unwrap();
        assert!(read_location_file(&file).is_none(), "forgetting the choice returns to the default");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_hash_changes_with_content_and_branch_totals_add_up() {
        let dir = std::env::temp_dir().join(format!("thundercraft-hash-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("one.jpg");
        let f2 = dir.join("two.jpg");
        fs::write(&f1, b"same-size-content-A").unwrap();
        fs::write(&f2, b"same-size-content-B").unwrap();
        assert_ne!(file_hash_hex(&f1), file_hash_hex(&f2));
        assert_eq!(file_hash_hex(&f1).unwrap().len(), 64, "SHA-256 hex is 64 chars (duplicate-finder ready)");
        fs::write(&f2, b"same-size-content-A").unwrap();
        assert_eq!(file_hash_hex(&f1), file_hash_hex(&f2));

        let counts = vec![
            (PathBuf::from(r"C:\Photos\Holiday"), 3_i64),
            (PathBuf::from(r"C:\Photos\Family"), 2),
            (PathBuf::from(r"D:\Archive\2024"), 5),
        ];
        let roots = build_branch_tree(&counts);
        assert_eq!(roots.len(), 2, "C: and D: roots");
        let c_root = roots.iter().find(|n| n.folder == PathBuf::from("C:\\")).expect("C root");
        assert_eq!(c_root.total, 5);
        let photos = c_root.children.iter().find(|n| n.folder == PathBuf::from(r"C:\Photos")).expect("Photos node");
        assert_eq!((photos.direct, photos.total), (0, 5));
        let holiday = photos.children.iter().find(|n| n.folder == PathBuf::from(r"C:\Photos\Holiday")).unwrap();
        assert_eq!((holiday.direct, holiday.total), (3, 3));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_thumbnail_is_one_blob_and_gc_removes_it_with_last_reference() {
        let db = temp_db("sharedthumb");
        let cache = PhotoCache::open_at(db.clone()).unwrap();
        let hash = "a".repeat(64);
        let drive_c = r"C:\Photos\Holiday\a.jpg";
        let drive_d = r"D:\Backup\Holiday\a.jpg";
        let mut ea = sample(drive_c);
        ea.file_hash = hash.clone();
        let mut ed = sample(drive_d);
        ed.file_hash = hash.clone();
        cache.put_metadata(&ea).unwrap();
        cache.put_metadata(&ed).unwrap();

        // Render once for the C: copy: the D: copy reads the same blob
        // without the thumbnail workers doing any work.
        cache.put_thumbnail(Path::new(drive_c), b"SHAREDTHUMB").unwrap();
        assert_eq!(cache.thumbnail_jpeg(Path::new(drive_c)).unwrap(), b"SHAREDTHUMB");
        assert_eq!(cache.thumbnail_jpeg(Path::new(drive_d)).unwrap(), b"SHAREDTHUMB");
        let rows: i64 = cache
            .conn
            .query_row("SELECT COUNT(*) FROM thumbs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1, "one shared blob for two identical photos");
        assert_eq!(cache.stats().thumb_bytes, b"SHAREDTHUMB".len() as i64);

        // Deleting the first copy keeps the shared blob for the second.
        assert_eq!(cache.remove(Path::new(drive_c)), 1);
        assert_eq!(cache.thumbnail_jpeg(Path::new(drive_d)).unwrap(), b"SHAREDTHUMB");
        assert_eq!(cache.stats().thumb_bytes, b"SHAREDTHUMB".len() as i64);

        // Deleting the last reference removes the shared blob too.
        assert_eq!(cache.remove(Path::new(drive_d)), 1);
        let rows: i64 = cache
            .conn
            .query_row("SELECT COUNT(*) FROM thumbs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "no orphan left after the last reference goes");
        assert_eq!(cache.stats().thumb_bytes, 0);

        // Bulk removals (clear_branch) also garbage-collect shared blobs.
        cache.put_metadata(&ea).unwrap();
        cache.put_thumbnail(Path::new(drive_c), b"OTHER").unwrap();
        assert_eq!(cache.clear_branch(Path::new(r"C:\Photos")), 1);
        assert_eq!(cache.stats().thumb_bytes, 0, "branch clear leaves no orphan thumbnail");
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn legacy_inline_thumbnail_migrates_lazily_on_first_read() {
        let db = temp_db("lazy");
        let cache = PhotoCache::open_at(db.clone()).unwrap();
        let hash = "b".repeat(64);
        let a = r"C:\Photos\a.jpg";
        let b = r"D:\Backup\a.jpg";
        let mut ea = sample(a);
        ea.file_hash = hash.clone();
        let mut eb = sample(b);
        eb.file_hash = hash.clone();
        cache.put_metadata(&ea).unwrap();
        cache.put_metadata(&eb).unwrap();
        // Simulate an older database: the blob sits inline in photos.
        cache
            .conn
            .execute(
                "UPDATE photos SET thumb_jpeg = ?1 WHERE path = ?2",
                params![b"LEGACYBLOB".as_slice(), a],
            )
            .unwrap();
        let thumbs_before: i64 = cache
            .conn
            .query_row("SELECT COUNT(*) FROM thumbs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(thumbs_before, 0);

        // First read moves it into the shared table and clears the
        // inline column; the identical copy now sees it too.
        assert_eq!(cache.thumbnail_jpeg(Path::new(a)).unwrap(), b"LEGACYBLOB");
        let inline: Option<Vec<u8>> = cache
            .conn
            .query_row("SELECT thumb_jpeg FROM photos WHERE path = ?1", params![a], |r| r.get(0))
            .unwrap();
        assert!(inline.is_none(), "inline legacy blob cleared after migration");
        let thumbs_after: i64 = cache
            .conn
            .query_row("SELECT COUNT(*) FROM thumbs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(thumbs_after, 1);
        assert_eq!(cache.thumbnail_jpeg(Path::new(b)).unwrap(), b"LEGACYBLOB");
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn branch_prefix_queries_stay_inside_the_branch_and_backfill_path_key() {
        // Range helper: a sibling folder with the same name prefix
        // (`C:\Photos2`) is outside `C:\Photos`, and a drive root
        // covers every path on that drive.
        let (prefix, upper) = branch_sql_range(r"c:\photos").unwrap();
        assert_eq!(prefix, r"c:\photos\");
        assert!(r"c:\photos\a.jpg" >= prefix.as_str() && r"c:\photos\a.jpg" < upper.as_str());
        assert!(r"c:\photos\sub\a.jpg" < upper.as_str());
        assert!(r"c:\photos2\a.jpg" < prefix.as_str(), "sibling prefix folder sits below the range");
        let (p_root, u_root) = branch_sql_range(r"c:\").unwrap();
        assert_eq!((p_root.as_str(), u_root.as_str()), (r"c:\", r"c:]"));
        assert!(r"c:\z\a.jpg" < u_root.as_str(), "drive root covers names up to z");

        let db = temp_db("prefix");
        let cache = PhotoCache::open_at(db.clone()).unwrap();
        for p in [
            r"C:\Photos\a.jpg",
            r"C:\Photos\sub\b.jpg",
            r"C:\Photos2\c.jpg",
            r"C:\Other\d.jpg",
            r"D:\Photos\e.jpg",
        ] {
            cache.put_metadata(&sample(p)).unwrap();
            cache.put_thumbnail(Path::new(p), b"T").unwrap();
        }

        // rename_branch re-keys the moved rows and keeps the sibling.
        assert_eq!(cache.rename_branch(Path::new(r"C:\Photos"), Path::new(r"D:\Moved")), 2);
        assert!(cache.get(Path::new(r"D:\Moved\a.jpg")).is_some());
        assert!(cache.get(Path::new(r"D:\Moved\sub\b.jpg")).is_some());
        assert!(cache.get(Path::new(r"C:\Photos2\c.jpg")).is_some(), "sibling prefix untouched");
        let key: String = cache
            .conn
            .query_row(
                "SELECT path_key FROM photos WHERE path = ?1",
                params![r"D:\Moved\a.jpg"],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(key, r"d:\moved\a.jpg", "renamed row got its new path_key");

        // Case-insensitive branch clear (entered folder case differs).
        assert_eq!(cache.clear_branch(Path::new(r"d:\moved")), 2);
        assert!(cache.get(Path::new(r"C:\Photos2\c.jpg")).is_some());
        assert!(cache.get(Path::new(r"D:\Photos\e.jpg")).is_some());

        // Simulate a pre-v3 database (path_key empty), reopen: the
        // open-time backfill rebuilds the keys and prefix queries work.
        cache
            .conn
            .execute("UPDATE photos SET path_key = ''", [])
            .unwrap();
        drop(cache);
        let cache = PhotoCache::open_at(db.clone()).unwrap();
        let missing: i64 = cache
            .conn
            .query_row(
                "SELECT COUNT(*) FROM photos WHERE path_key IS NULL OR path_key = ''",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(missing, 0, "path_key backfilled on open");
        assert_eq!(cache.clear_branch(Path::new(r"C:\")), 2, "drive root clears only C:");
        assert!(cache.get(Path::new(r"D:\Photos\e.jpg")).is_some(), "D: untouched");
        let _ = fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn norm_keys_treat_drive_roots_and_separators_consistently() {
        assert_eq!(norm_key(r"C:\Photos\Holiday\\"), r"c:\photos\holiday");
        assert_eq!(norm_key("C:/Photos/Holiday"), r"c:\photos\holiday");
        assert_eq!(norm_key("C:\\"), r"c:\");
        assert!(is_same_or_under(r"c:\anything\x.jpg", r"c:\"));
        assert!(is_same_or_under(r"c:\photos2\x.jpg", r"c:\photos") == false);
        assert!(is_same_or_under(r"c:\photos\x.jpg", r"c:\photos"));
    }
}
