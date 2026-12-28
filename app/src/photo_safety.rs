use crate::cache_db::{self, PhotoCache};
use crate::photo_sync::{SyncAction, SyncActionKind, SyncPlan};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafetyResult {
    pub action_index: usize,
    pub status: String,
    pub source: Option<PathBuf>,
    pub destination: PathBuf,
    pub quarantine_path: Option<PathBuf>,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplyReport {
    pub results: Vec<SafetyResult>,
    pub completed: usize,
    pub failed: usize,
    pub skipped: usize,
}

fn now_nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos()
}

fn escape_line(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

fn journal_path() -> PathBuf {
    cache_db::app_data_dir().join("photo-sync-journal.log")
}

fn append_journal(line: &str) -> Result<(), String> {
    let path = journal_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("cannot create journal folder: {error}"))?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| format!("cannot open sync journal: {error}"))?;
    writeln!(file, "{}", line).map_err(|error| format!("cannot write sync journal: {error}"))
}

fn quarantine_dir(destination: &Path) -> Option<PathBuf> {
    let parent = destination.parent()?;
    Some(parent.join(".thundercraft-quarantine"))
}

/// Quarantine folders made during this run of the app. They are
/// removed when the app closes, so no folder walk is needed to find
/// them again.
static QUARANTINE_FOLDERS: std::sync::OnceLock<std::sync::Mutex<Vec<PathBuf>>> = std::sync::OnceLock::new();

fn quarantine_folders() -> &'static std::sync::Mutex<Vec<PathBuf>> {
    QUARANTINE_FOLDERS.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

fn remember_quarantine_folder(dir: &Path) {
    if let Ok(mut folders) = quarantine_folders().lock() {
        if !folders.iter().any(|existing| existing == dir) {
            folders.push(dir.to_path_buf());
        }
    }
}

/// Remove every file in the quarantine folders made during this run,
/// then remove those folders. Called when the app closes.
pub fn cleanup_recorded_quarantine() {
    let folders = match quarantine_folders().lock() {
        Ok(mut folders) => std::mem::take(&mut *folders),
        Err(_) => return,
    };
    for folder in folders {
        let Ok(entries) = fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
        let _ = fs::remove_dir(&folder);
    }
}

fn unique_quarantine_path(destination: &Path) -> Option<PathBuf> {
    let dir = quarantine_dir(destination)?;
    fs::create_dir_all(&dir).ok()?;
    remember_quarantine_folder(&dir);
    let name = destination.file_name()?.to_string_lossy().to_string();
    let mut candidate = dir.join(format!("{name}.{}.{:x}", std::process::id(), now_nanos()));
    let mut counter = 0u32;
    while candidate.exists() {
        counter += 1;
        candidate = dir.join(format!("{name}.{}.{:x}.{counter}", std::process::id(), now_nanos()));
    }
    Some(candidate)
}

fn preserve_modified_time(destination: &Path, source: &Path) {
    if let Ok(metadata) = fs::metadata(source) {
        if let Ok(modified) = metadata.modified() {
            #[cfg(target_os = "windows")]
            {
                if let Ok(duration) = modified.duration_since(UNIX_EPOCH) {
                    let secs = duration.as_secs();
                    if let Some(dt) = chrono::DateTime::from_timestamp(secs as i64, 0) {
                        let when = dt.with_timezone(&chrono::Local)
                            .format("%Y-%m-%d %H:%M:%S")
                            .to_string();
                        let path = destination.display().to_string().replace('\'', "''");
                        let command = format!("(Get-Item -LiteralPath '{path}').LastWriteTime = '{when}'");
                        let _ = std::process::Command::new("powershell")
                            .args(["-NoProfile", "-Command", &command])
                            .output();
                    }
                }
            }
            #[cfg(not(target_os = "windows"))]
            let _ = (modified, destination);
        }
    }
}

pub fn prepare_action(action: &SyncAction) -> Result<(), String> {
    match action.kind {
        SyncActionKind::Copy | SyncActionKind::Overwrite => {
            let source = action.source.as_ref().ok_or_else(|| "copy action has no source".to_string())?;
            if !source.is_file() {
                return Err(format!("source disappeared: {}", source.display()));
            }
            if !action.destination.parent().map(|parent| parent.is_dir()).unwrap_or(false) {
                return Err(format!("destination folder unavailable: {}", action.destination.display()));
            }
            if action.destination.is_dir() {
                return Err(format!("destination is a folder: {}", action.destination.display()));
            }
            if let Some(expected) = &action.destination_hash {
                if expected.is_empty() {
                    if action.destination.exists() { return Err(format!("destination appeared since scan: {}", action.destination.display())); }
                } else {
                    let actual = cache_db::file_hash_hex(&action.destination)
                        .ok_or_else(|| format!("destination disappeared: {}", action.destination.display()))?;
                    if actual != *expected { return Err(format!("destination changed since scan: {}", action.destination.display())); }
                }
            }
            if let Some(expected) = &action.expected_hash {
                let actual = cache_db::file_hash_hex(source)
                    .ok_or_else(|| format!("cannot rehash source: {}", source.display()))?;
                if actual != *expected {
                    return Err(format!("source changed since the plan: {}", source.display()));
                }
            }
        }
        SyncActionKind::QuarantineDelete => {
            if !action.destination.is_file() {
                return Err(format!("delete target disappeared: {}", action.destination.display()));
            }
            if let Some(expected) = &action.expected_hash {
                let actual = cache_db::file_hash_hex(&action.destination)
                    .ok_or_else(|| format!("cannot rehash delete target: {}", action.destination.display()))?;
                if actual != *expected {
                    return Err(format!("delete target changed since the plan: {}", action.destination.display()));
                }
            }
        }
    }
    Ok(())
}

fn staged_copy(source: &Path, destination: &Path) -> Result<PathBuf, String> {
    let parent = destination.parent().ok_or_else(|| "destination has no parent".to_string())?;
    fs::create_dir_all(parent).map_err(|error| format!("cannot create destination folder: {error}"))?;
    let name = destination.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let staged = parent.join(format!(
        ".thundercraft-sync-{pid}-{now}-{name}.tmp",
        pid = std::process::id(),
        now = now_nanos(),
    ));
    fs::copy(source, &staged).map_err(|error| format!("cannot stage copy: {error}"))?;
    if let Some(expected) = cache_db::file_hash_hex(source) {
        if cache_db::file_hash_hex(&staged).as_deref() != Some(expected.as_str()) {
            let _ = fs::remove_file(&staged);
            return Err("staged copy hash does not match source".to_string());
        }
    } else {
        let _ = fs::remove_file(&staged);
        return Err("cannot hash staged source".to_string());
    }
    Ok(staged)
}

fn quarantine_file(destination: &Path) -> Result<PathBuf, String> {
    let quarantine = unique_quarantine_path(destination)
        .ok_or_else(|| format!("cannot create quarantine for {}", destination.display()))?;
    fs::copy(destination, &quarantine)
        .map_err(|error| format!("cannot copy delete target to quarantine: {error}"))?;
    let original_hash = cache_db::file_hash_hex(destination);
    let quarantine_hash = cache_db::file_hash_hex(&quarantine);
    if original_hash.is_none() || quarantine_hash != original_hash {
        let _ = fs::remove_file(&quarantine);
        return Err("quarantine copy hash does not match delete target".to_string());
    }
    Ok(quarantine)
}

pub fn apply_action(action: &SyncAction) -> Result<Option<PathBuf>, String> {
    prepare_action(action)?;
    match action.kind {
        SyncActionKind::Copy | SyncActionKind::Overwrite => {
            let source = action.source.as_ref().ok_or_else(|| "copy action has no source".to_string())?;
            let staged = staged_copy(source, &action.destination)?;

            let rollback = if action.destination.is_file() {
                Some(quarantine_file(&action.destination)?)
            } else {
                None
            };

            if rollback.is_some() {
                if let Err(error) = fs::remove_file(&action.destination) {
                    let _ = fs::remove_file(&staged);
                    return Err(format!("cannot remove destination before replace: {error}"));
                }
            }
            append_journal(&format!(
                "prepare kind={kind} source={source} destination={destination}",
                kind = if action.kind == SyncActionKind::Overwrite { "overwrite" } else { "copy" },
                source = escape_line(&source.display().to_string()),
                destination = escape_line(&action.destination.display().to_string()),
            ))?;
            if let Err(error) = fs::rename(&staged, &action.destination) {
                let _ = fs::remove_file(&staged);
                if let Some(rollback) = rollback {
                    let _ = fs::copy(&rollback, &action.destination);
                }
                return Err(format!("cannot install staged file: {error}"));
            }
            preserve_modified_time(&action.destination, source);
            append_journal(&format!(
                "apply kind={kind} source={source} destination={destination}",
                kind = if action.kind == SyncActionKind::Overwrite { "overwrite" } else { "copy" },
                source = escape_line(&source.display().to_string()),
                destination = escape_line(&action.destination.display().to_string()),
            ))?;
            Ok(rollback)
        }
        SyncActionKind::QuarantineDelete => {
            append_journal(&format!(
                "prepare kind=quarantine_delete destination={destination}",
                destination = escape_line(&action.destination.display().to_string()),
            ))?;
            let quarantine = quarantine_file(&action.destination)?;
            if let Err(error) = fs::remove_file(&action.destination) {
                let _ = fs::remove_file(&quarantine);
                return Err(format!("cannot remove quarantined target: {error}"));
            }
            append_journal(&format!(
                "apply kind=quarantine_delete destination={destination} quarantine={quarantine}",
                destination = escape_line(&action.destination.display().to_string()),
                quarantine = escape_line(&quarantine.display().to_string()),
            ))?;
            Ok(Some(quarantine))
        }
    }
}

pub fn apply_sync_plan(
    _plan: &SyncPlan,
    actions: &[SyncAction],
    cache: Option<&PhotoCache>,
    confirmed: bool,
) -> ApplyReport {
    let mut results = Vec::new();
    let mut completed = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;

    for (index, action) in actions.iter().enumerate() {
        if !confirmed {
            skipped += 1;
            results.push(SafetyResult {
                action_index: index,
                status: "skipped".to_string(),
                source: action.source.clone(),
                destination: action.destination.clone(),
                quarantine_path: None,
                message: "sync action requires explicit confirmation".to_string(),
            });
            continue;
        }
        match apply_action(action) {
            Ok(quarantine) => {
                completed += 1;
                if let Some(cache) = cache {
                    if action.kind != SyncActionKind::QuarantineDelete {
                        let _ = cache.remove(&action.destination);
                        if crate::is_image(&action.destination) {
                            if let Some(source) = &action.source {
                                let _ = cache.duplicate_entry(source, &action.destination);
                            }
                        }
                    } else {
                        let _ = cache.remove(&action.destination);
                    }
                }
                results.push(SafetyResult {
                    action_index: index,
                    status: "completed".to_string(),
                    source: action.source.clone(),
                    destination: action.destination.clone(),
                    quarantine_path: quarantine,
                    message: "action completed".to_string(),
                });
            }
            Err(error) => {
                failed += 1;
                results.push(SafetyResult {
                    action_index: index,
                    status: "failed".to_string(),
                    source: action.source.clone(),
                    destination: action.destination.clone(),
                    quarantine_path: None,
                    message: error,
                });
            }
        }
    }
    ApplyReport { results, completed, failed, skipped }
}

#[allow(dead_code)]
pub fn recover_interrupted_actions() -> Result<Vec<String>, String> {
    let path = journal_path();
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(&path).map_err(|error| format!("cannot read sync journal: {error}"))?;
    Ok(text.lines().filter(|line| !line.trim().is_empty()).map(|line| line.to_string()).collect())
}

pub fn list_quarantine_items() -> Result<Vec<PathBuf>, String> {
        let mut out = Vec::new();
        let mut roots = Vec::new();
        #[cfg(target_os = "windows")]
        {
            for drive in crate::fresh_system_drives() {
                roots.push(drive.root);
            }
        }
        #[cfg(not(target_os = "windows"))]
        roots.push(PathBuf::from("/"));

        for root in roots {
            if !root.is_dir() { continue; }
            let mut stack = vec![root];
            while let Some(folder) = stack.pop() {
                let entries = match fs::read_dir(&folder) {
                    Ok(entries) => entries,
                    Err(_) => continue,
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        if path.file_name().and_then(|name| name.to_str()) == Some(".thundercraft-quarantine") {
                            if let Ok(files) = fs::read_dir(&path) {
                                for file in files.flatten() {
                                    if file.path().is_file() {
                                        out.push(file.path());
                                    }
                                }
                            }
                        } else {
                            stack.push(path);
                        }
                    }
                }
            }
        }
        out.sort_by(|a, b| a.display().to_string().to_lowercase().cmp(&b.display().to_string().to_lowercase()));
        Ok(out)
    }

pub fn purge_quarantine(quarantine: &Path) -> Result<(), String> {
        if quarantine.file_name().and_then(|name| name.to_str()).is_none()
            || !quarantine.is_file()
        {
            return Err(format!("invalid quarantine item: {}", quarantine.display()));
        }
        fs::remove_file(quarantine).map_err(|error| format!("cannot purge quarantine item: {error}"))
    }

pub fn restore_quarantine(quarantine: &Path, destination: &Path) -> Result<(), String> {
        if !quarantine.is_file() {
            return Err(format!("quarantine item does not exist: {}", quarantine.display()));
        }
        if destination.is_dir() {
            return Err(format!("restore destination is a folder: {}", destination.display()));
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| format!("cannot create restore folder: {error}"))?;
        }
        fs::copy(quarantine, destination)
            .map_err(|error| format!("cannot restore quarantine item: {error}"))?;
        fs::remove_file(quarantine).map_err(|error| format!("restored but could not remove quarantine copy: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::photo_sync::{SyncActionKind, SyncPlan, SyncMode};
    use std::collections::BTreeMap;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "thundercraft-photo-safety-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn copy_and_quarantine_delete_are_verified_and_reversible() {
        let root = temp_dir("copy-delete");
        let source = root.join("source.jpg");
        let destination = root.join("destination.jpg");
        fs::write(&source, b"new-photo").unwrap();
        let hash = cache_db::file_hash_hex(&source).unwrap();
        let copy = SyncAction {
            kind: SyncActionKind::Copy,
            source: Some(source.clone()),
            destination: destination.clone(),
            relative_path: "destination.jpg".to_string(),
            expected_hash: Some(hash.clone()),
            destination_hash: None,
        };
        assert!(apply_action(&copy).is_ok());
        assert_eq!(cache_db::file_hash_hex(&destination).as_deref(), Some(hash.as_str()));

        fs::write(&source, b"changed-after-plan").unwrap();
        assert!(prepare_action(&copy).is_err());
        fs::write(&source, b"new-photo").unwrap();

        let delete = SyncAction {
            kind: SyncActionKind::QuarantineDelete,
            source: None,
            destination: destination.clone(),
            relative_path: "destination.jpg".to_string(),
            expected_hash: Some(hash),
            destination_hash: None,
        };
        let quarantine = apply_action(&delete).unwrap().unwrap();
        assert!(!destination.exists());
        assert!(quarantine.is_file());
        assert_eq!(cache_db::file_hash_hex(&quarantine).unwrap(), cache_db::file_hash_hex(&source).unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn partial_report_keeps_completed_failed_and_skipped_counts() {
        let root = temp_dir("report");
        let missing = root.join("missing.jpg");
        let action = SyncAction {
            kind: SyncActionKind::QuarantineDelete,
            source: None,
            destination: missing,
            relative_path: "missing.jpg".to_string(),
            expected_hash: Some("0".repeat(64)),
            destination_hash: None,
        };
        let plan = SyncPlan {
            left_root: root.clone(),
            right_root: root.clone(),
            mode: SyncMode::Review,
            rows: Vec::new(),
            decisions: BTreeMap::new(),
        };
        let report = apply_sync_plan(&plan, &[action], None, true);
        assert_eq!(report.completed, 0);
        assert_eq!(report.failed, 1);
        assert_eq!(report.skipped, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn quarantine_restore_moves_copy_back_and_removes_quarantine() {
        let root = temp_dir("restore");
        let quarantine = root.join("a.jpg.retained");
        let destination = root.join("restored").join("a.jpg");
        fs::write(&quarantine, b"retained-photo").unwrap();
        restore_quarantine(&quarantine, &destination).unwrap();
        assert!(!quarantine.exists());
        assert_eq!(fs::read(destination).unwrap(), b"retained-photo");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn appeared_or_changed_destination_is_never_overwritten() {
        let root = temp_dir("destination-stale");
        let source = root.join("source.jpg");
        let destination = root.join("destination.jpg");
        fs::write(&source, b"source").unwrap();
        fs::write(&destination, b"changed").unwrap();
        let mut action = SyncAction {
            kind: SyncActionKind::Copy, source: Some(source), destination: destination.clone(),
            relative_path: "destination.jpg".to_string(), expected_hash: None, destination_hash: Some(String::new()),
        };
        assert!(prepare_action(&action).is_err());
        action.destination_hash = Some("0".repeat(64));
        assert!(prepare_action(&action).is_err());
        assert_eq!(fs::read(destination).unwrap(), b"changed");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unconfirmed_apply_skips_every_action() {
        let root = temp_dir("unconfirmed");
        let action = SyncAction {
            kind: SyncActionKind::Copy,
            source: Some(root.join("missing-source.jpg")),
            destination: root.join("destination.jpg"),
            relative_path: "destination.jpg".to_string(),
            expected_hash: Some("0".repeat(64)),
            destination_hash: None,
        };
        let plan = SyncPlan {
            left_root: root.clone(),
            right_root: root.clone(),
            mode: SyncMode::Review,
            rows: Vec::new(),
            decisions: BTreeMap::new(),
        };
        let report = apply_sync_plan(&plan, &[action], None, false);
        assert_eq!(report.completed, 0);
        assert_eq!(report.failed, 0);
        assert_eq!(report.skipped, 1);
        assert_eq!(report.results[0].status, "skipped");
        let _ = fs::remove_dir_all(&root);
    }
}
