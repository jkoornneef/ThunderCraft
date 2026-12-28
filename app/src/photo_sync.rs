use crate::photo_library::{ScanItem, ScanItemKind, ScanResult};
use crate::cache_db::LibraryObservation;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncMode {
    Review,
    Mirror,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncSide {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncStatus {
    Same,
    Different,
    OnlyInLeft,
    OnlyInRight,
    SidecarOnly,
    Unavailable,
    Conflict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncDecision {
    Leave,
    #[allow(dead_code)]
    KeepDifferent,
    CopyLeftToRight,
    CopyRightToLeft,
    DeleteLeft,
    DeleteRight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MissingEvidence {
    Unknown,
    PreviouslyAbsent,
    PreviouslyPresent,
    RootUnavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncRow {
    pub relative_path: String,
    pub status: SyncStatus,
    pub missing_evidence: MissingEvidence,
    pub left_photo: Option<ScanItem>,
    pub right_photo: Option<ScanItem>,
    pub left_sidecar: Option<ScanItem>,
    pub right_sidecar: Option<ScanItem>,
}

impl SyncRow {
    pub fn decision_default(&self, mode: SyncMode) -> SyncDecision {
        match (mode, self.status) {
            (SyncMode::Review, _) => SyncDecision::Leave,
            (SyncMode::Mirror, SyncStatus::OnlyInLeft) => SyncDecision::CopyLeftToRight,
            (SyncMode::Mirror, SyncStatus::OnlyInRight) => SyncDecision::DeleteRight,
            (SyncMode::Mirror, SyncStatus::Different) => SyncDecision::Leave,
            (SyncMode::Mirror, SyncStatus::Conflict) => SyncDecision::Leave,
            (SyncMode::Mirror, SyncStatus::SidecarOnly) => SyncDecision::CopyLeftToRight,
            (SyncMode::Mirror, _) => SyncDecision::Leave,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncPlan {
    pub left_root: PathBuf,
    pub right_root: PathBuf,
    pub mode: SyncMode,
    pub rows: Vec<SyncRow>,
    pub decisions: BTreeMap<String, SyncDecision>,
}

fn item_map(result: &ScanResult, root: &Path, kind: ScanItemKind) -> BTreeMap<String, ScanItem> {
    let mut out = BTreeMap::new();
    let root_key = crate::cache_db::norm_key(&root.display().to_string());
    for item in &result.items {
        if item.root_key == root_key && item.kind == kind {
            out.insert(item.relative_path.clone(), item.clone());
        }
    }
    out
}

fn relative_keys(left: &BTreeMap<String, ScanItem>, right: &BTreeMap<String, ScanItem>) -> Vec<String> {
    let mut keys: BTreeMap<String, ()> = BTreeMap::new();
    keys.extend(left.keys().cloned().map(|key| (key, ())));
    keys.extend(right.keys().cloned().map(|key| (key, ())));
    keys.into_keys().collect()
}

pub fn build_sync_plan(
    left_root: &Path,
    right_root: &Path,
    left: &ScanResult,
    right: &ScanResult,
    mode: SyncMode,
) -> Result<SyncPlan, String> {
    build_sync_plan_with_observations(left_root, right_root, left, right, mode, &[])
}

pub fn build_sync_plan_with_observations(
    left_root: &Path,
    right_root: &Path,
    left: &ScanResult,
    right: &ScanResult,
    mode: SyncMode,
    previous: &[LibraryObservation],
) -> Result<SyncPlan, String> {
    crate::photo_library::validate_roots(&[left_root.to_path_buf(), right_root.to_path_buf()])?;

    let left_photos = item_map(left, left_root, ScanItemKind::Photo);
    let right_photos = item_map(right, right_root, ScanItemKind::Photo);
    let left_sidecars = item_map(left, left_root, ScanItemKind::Sidecar);
    let right_sidecars = item_map(right, right_root, ScanItemKind::Sidecar);

    let mut keys = relative_keys(&left_photos, &right_photos);
    for key in left_sidecars.keys().chain(right_sidecars.keys()) {
        let stem = key.rsplit_once('.').map(|(s, _)| s).unwrap_or(key);
        if !keys.iter().any(|existing| existing.rsplit_once('.').map(|(s, _)| s).unwrap_or(existing) == stem) && !keys.contains(key) {
            keys.push(key.clone());
        }
    }
    keys.sort();

    let mut rows = Vec::new();
    for relative in keys {
        let left_photo = left_photos.get(&relative).cloned();
        let right_photo = right_photos.get(&relative).cloned();
        let stem = relative.rsplit_once('.').map(|(s, _)| s).unwrap_or(&relative);
        let sidecar_key = format!("{stem}.txt");
        let left_sidecar = left_sidecars.get(&sidecar_key).cloned();
        let right_sidecar = right_sidecars.get(&sidecar_key).cloned();
        let photo_status = match (&left_photo, &right_photo) {
            (None, None) => None,
            (Some(_), None) => Some(SyncStatus::OnlyInLeft),
            (None, Some(_)) => Some(SyncStatus::OnlyInRight),
            (Some(left), Some(right)) if left.file_hash == right.file_hash => Some(SyncStatus::Same),
            (Some(_), Some(_)) => Some(SyncStatus::Different),
        };
        let status = match (photo_status, &left_sidecar, &right_sidecar) {
            (Some(status), _, _) => {
                if status == SyncStatus::Same
                    && ((left_sidecar.is_some() && right_sidecar.is_none())
                        || (left_sidecar.is_none() && right_sidecar.is_some())
                        || (left_sidecar.is_some() && right_sidecar.is_some()
                            && left_sidecar.as_ref().unwrap().file_hash
                                != right_sidecar.as_ref().unwrap().file_hash))
                {
                    SyncStatus::SidecarOnly
                } else {
                    status
                }
            }
            (None, Some(_), None) => SyncStatus::OnlyInLeft,
            (None, None, Some(_)) => SyncStatus::OnlyInRight,
            (None, Some(left), Some(right)) if left.file_hash == right.file_hash => SyncStatus::Same,
            (None, Some(_), Some(_)) => SyncStatus::Conflict,
            (None, None, None) => SyncStatus::Unavailable,
        };
        rows.push(SyncRow {
            relative_path: relative.clone(),
            status,
            missing_evidence: match status {
                SyncStatus::OnlyInLeft => {
                    let right_key = crate::cache_db::norm_key(&right_root.display().to_string());
                    if previous.iter().any(|observation|
                        observation.root_key == right_key
                            && observation.kind == "photo"
                            && observation.relative_path.rsplit_once('.')
                                .map(|(stem, _)| stem.to_lowercase())
                                .unwrap_or_else(|| observation.relative_path.to_lowercase())
                                == relative
                    ) {
                        MissingEvidence::PreviouslyPresent
                    } else {
                        MissingEvidence::Unknown
                    }
                }
                SyncStatus::OnlyInRight => {
                    let left_key = crate::cache_db::norm_key(&left_root.display().to_string());
                    if previous.iter().any(|observation|
                        observation.root_key == left_key
                            && observation.kind == "photo"
                            && observation.relative_path.rsplit_once('.')
                                .map(|(stem, _)| stem.to_lowercase())
                                .unwrap_or_else(|| observation.relative_path.to_lowercase())
                                == relative
                    ) {
                        MissingEvidence::PreviouslyPresent
                    } else {
                        MissingEvidence::Unknown
                    }
                }
                SyncStatus::Unavailable => MissingEvidence::RootUnavailable,
                _ => MissingEvidence::PreviouslyAbsent,
            },
            left_photo,
            right_photo,
            left_sidecar,
            right_sidecar,
        });
    }
    for issue in left.issues.iter().chain(right.issues.iter()) {
        let root = if issue.path.starts_with(left_root) { left_root } else { right_root };
        if let Ok(path) = issue.path.strip_prefix(root) {
            let key = crate::cache_db::norm_key(&path.display().to_string());
            if let Some(row) = rows.iter_mut().find(|row| row.relative_path == key) {
                row.status = SyncStatus::Unavailable;
            }
        }
    }

    let mut decisions = BTreeMap::new();
    for row in &rows {
        decisions.insert(row.relative_path.clone(), row.decision_default(mode));
    }
    Ok(SyncPlan {
        left_root: left_root.to_path_buf(),
        right_root: right_root.to_path_buf(),
        mode,
        rows,
        decisions,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncActionKind {
    Copy,
    Overwrite,
    QuarantineDelete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncAction {
    pub kind: SyncActionKind,
    pub source: Option<PathBuf>,
    pub destination: PathBuf,
    pub relative_path: String,
    pub expected_hash: Option<String>,
    pub destination_hash: Option<String>,
}

pub fn plan_sync_actions(plan: &SyncPlan) -> Vec<SyncAction> {
    let mut actions = Vec::new();
    for row in &plan.rows {
        let decision = plan.decisions.get(&row.relative_path).copied().unwrap_or(SyncDecision::Leave);
        match decision {
            SyncDecision::Leave | SyncDecision::KeepDifferent => {}
            SyncDecision::CopyLeftToRight => {
                let photos_equal = match (&row.left_photo, &row.right_photo) {
                    (Some(left), Some(right)) => left.file_hash == right.file_hash,
                    _ => false,
                };
                if let Some(photo) = &row.left_photo {
                    if !photos_equal {
                        let destination = row.right_photo.as_ref().map(|p| p.path.clone()).unwrap_or_else(|| {
                            plan.right_root.join(photo.path.strip_prefix(&plan.left_root).unwrap_or(Path::new(&row.relative_path)))
                        });
                        actions.push(SyncAction {
                            kind: if row.right_photo.is_some() { SyncActionKind::Overwrite } else { SyncActionKind::Copy },
                            source: Some(photo.path.clone()),
                            destination,
                            relative_path: row.relative_path.clone(),
                            expected_hash: Some(photo.file_hash.clone()),
                            destination_hash: Some(row.right_photo.as_ref().map(|p| p.file_hash.clone()).unwrap_or_default()),
                        });
                    }
                }
                if let Some(sidecar) = &row.left_sidecar {
                    let destination = row.right_sidecar.as_ref().map(|p| p.path.clone()).unwrap_or_else(|| {
                        plan.right_root.join(sidecar.path.strip_prefix(&plan.left_root).unwrap_or(Path::new(&row.relative_path))).with_extension("txt")
                    });
                    actions.push(SyncAction {
                        kind: if row.right_sidecar.is_some() { SyncActionKind::Overwrite } else { SyncActionKind::Copy },
                        source: Some(sidecar.path.clone()),
                        destination,
                        relative_path: format!("{}.sidecar", row.relative_path),
                        expected_hash: Some(sidecar.file_hash.clone()),
                        destination_hash: Some(row.right_sidecar.as_ref().map(|p| p.file_hash.clone()).unwrap_or_default()),
                    });
                } else if photos_equal {
                    // The right copy has a sidecar the left copy does not:
                    // remove it so the right side matches the left.
                    if let Some(sidecar) = &row.right_sidecar {
                        actions.push(SyncAction {
                            kind: SyncActionKind::QuarantineDelete,
                            source: None,
                            destination: sidecar.path.clone(),
                            relative_path: format!("{}.sidecar", row.relative_path),
                            expected_hash: Some(sidecar.file_hash.clone()),
                            destination_hash: None,
                        });
                    }
                }
            }
            SyncDecision::CopyRightToLeft => {
                let photos_equal = match (&row.left_photo, &row.right_photo) {
                    (Some(left), Some(right)) => left.file_hash == right.file_hash,
                    _ => false,
                };
                if let Some(photo) = &row.right_photo {
                    if !photos_equal {
                        let destination = row.left_photo.as_ref().map(|p| p.path.clone()).unwrap_or_else(|| {
                            plan.left_root.join(photo.path.strip_prefix(&plan.right_root).unwrap_or(Path::new(&row.relative_path)))
                        });
                        actions.push(SyncAction {
                            kind: if row.left_photo.is_some() { SyncActionKind::Overwrite } else { SyncActionKind::Copy },
                            source: Some(photo.path.clone()),
                            destination,
                            relative_path: row.relative_path.clone(),
                            expected_hash: Some(photo.file_hash.clone()),
                            destination_hash: Some(row.left_photo.as_ref().map(|p| p.file_hash.clone()).unwrap_or_default()),
                        });
                    }
                }
                if let Some(sidecar) = &row.right_sidecar {
                    let destination = row.left_sidecar.as_ref().map(|p| p.path.clone()).unwrap_or_else(|| {
                        plan.left_root.join(sidecar.path.strip_prefix(&plan.right_root).unwrap_or(Path::new(&row.relative_path))).with_extension("txt")
                    });
                    actions.push(SyncAction {
                        kind: if row.left_sidecar.is_some() { SyncActionKind::Overwrite } else { SyncActionKind::Copy },
                        source: Some(sidecar.path.clone()),
                        destination,
                        relative_path: format!("{}.sidecar", row.relative_path),
                        expected_hash: Some(sidecar.file_hash.clone()),
                        destination_hash: Some(row.left_sidecar.as_ref().map(|p| p.file_hash.clone()).unwrap_or_default()),
                    });
                } else if photos_equal {
                    // The left copy has a sidecar the right copy does not:
                    // remove it so the left side matches the right.
                    if let Some(sidecar) = &row.left_sidecar {
                        actions.push(SyncAction {
                            kind: SyncActionKind::QuarantineDelete,
                            source: None,
                            destination: sidecar.path.clone(),
                            relative_path: format!("{}.sidecar", row.relative_path),
                            expected_hash: Some(sidecar.file_hash.clone()),
                            destination_hash: None,
                        });
                    }
                }
            }
            SyncDecision::DeleteLeft => {
                if let Some(photo) = &row.left_photo {
                    actions.push(SyncAction {
                        kind: SyncActionKind::QuarantineDelete,
                        source: None,
                        destination: photo.path.clone(),
                        relative_path: row.relative_path.clone(),
                        expected_hash: Some(photo.file_hash.clone()),
                        destination_hash: None,
                    });
                }
                if let Some(sidecar) = &row.left_sidecar {
                    actions.push(SyncAction {
                        kind: SyncActionKind::QuarantineDelete,
                        source: None,
                        destination: sidecar.path.clone(),
                        relative_path: format!("{}.sidecar", row.relative_path),
                        expected_hash: Some(sidecar.file_hash.clone()),
                        destination_hash: None,
                    });
                }
            }
            SyncDecision::DeleteRight => {
                if let Some(photo) = &row.right_photo {
                    actions.push(SyncAction {
                        kind: SyncActionKind::QuarantineDelete,
                        source: None,
                        destination: photo.path.clone(),
                        relative_path: row.relative_path.clone(),
                        expected_hash: Some(photo.file_hash.clone()),
                        destination_hash: None,
                    });
                }
                if let Some(sidecar) = &row.right_sidecar {
                    actions.push(SyncAction {
                        kind: SyncActionKind::QuarantineDelete,
                        source: None,
                        destination: sidecar.path.clone(),
                        relative_path: format!("{}.sidecar", row.relative_path),
                        expected_hash: Some(sidecar.file_hash.clone()),
                        destination_hash: None,
                    });
                }
            }
        }
    }
    actions
}

pub fn direction_for(row: &SyncRow, side: SyncSide) -> Option<SyncDecision> {
    if matches!(row.status, SyncStatus::Same | SyncStatus::Unavailable) { return None; }
    let left = row.left_photo.is_some() || row.left_sidecar.is_some();
    let right = row.right_photo.is_some() || row.right_sidecar.is_some();
    Some(match (side, left, right) {
        (SyncSide::Left, true, false) => SyncDecision::DeleteLeft,
        (SyncSide::Right, false, true) => SyncDecision::DeleteRight,
        (SyncSide::Left, _, _) => SyncDecision::CopyRightToLeft,
        (SyncSide::Right, _, _) => SyncDecision::CopyLeftToRight,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::photo_library::{ScanIssue, ScanItemKind};
    use std::fs;

    fn temp_roots(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "thundercraft-photo-sync-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
        ));
        let left = dir.join("left");
        let right = dir.join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();
        (left, right)
    }

    fn photo(root: &Path, relative: &str, hash: &str) -> ScanItem {
        let root_key = crate::cache_db::norm_key(&root.display().to_string());
        ScanItem {
            path: root.join(relative),
            root_path: root.to_path_buf(),
            root_key,
            relative_path: relative.to_string(),
            kind: ScanItemKind::Photo,
            file_hash: hash.to_string(),
            file_size: 100,
            modified_nanos: 1,
        }
    }

    #[test]
    fn review_never_plans_missing_file_deletion() {
        let (left, right) = temp_roots("review");
        let left_scan = ScanResult {
            items: vec![photo(&left, "a.jpg", "a".repeat(64).as_str())],
            issues: Vec::<ScanIssue>::new(),
        };
        let right_scan = ScanResult { items: Vec::new(), issues: Vec::<ScanIssue>::new() };
        let plan = build_sync_plan(&left, &right, &left_scan, &right_scan, SyncMode::Review).unwrap();
        assert_eq!(plan.rows[0].status, SyncStatus::OnlyInLeft);
        assert_eq!(plan.rows[0].missing_evidence, MissingEvidence::Unknown);
        assert_eq!(plan.decisions.get("a.jpg").copied(), Some(SyncDecision::Leave));
        assert!(plan_sync_actions(&plan).is_empty());
        let _ = fs::remove_dir_all(left.parent().unwrap());
    }

    #[test]
    fn mirror_left_is_authoritative_but_conflict_is_reviewed() {
        let (left, right) = temp_roots("mirror");
        let left_scan = ScanResult {
            items: vec![photo(&left, "a.jpg", "a".repeat(64).as_str())],
            issues: Vec::<ScanIssue>::new(),
        };
        let right_scan = ScanResult {
            items: vec![photo(&right, "a.jpg", "b".repeat(64).as_str())],
            issues: Vec::<ScanIssue>::new(),
        };
        let plan = build_sync_plan(&left, &right, &left_scan, &right_scan, SyncMode::Mirror).unwrap();
        assert_eq!(plan.rows[0].status, SyncStatus::Different);
        assert_eq!(plan.decisions.get("a.jpg").copied(), Some(SyncDecision::Leave));
        assert!(plan_sync_actions(&plan).is_empty());
        let _ = fs::remove_dir_all(left.parent().unwrap());
    }

    #[test]
    fn reconciliation_keeps_extensions_and_maps_direction() {
        let (left, right) = temp_roots("directions");
        let left_scan = ScanResult { items: vec![photo(&left, "a.jpg", &"a".repeat(64))], issues: Vec::new() };
        let right_scan = ScanResult { items: vec![photo(&right, "a.png", &"a".repeat(64))], issues: Vec::new() };
        let plan = build_sync_plan(&left, &right, &left_scan, &right_scan, SyncMode::Review).unwrap();
        assert_eq!(plan.rows.len(), 2);
        assert_eq!(direction_for(&plan.rows[0], SyncSide::Left), Some(SyncDecision::DeleteLeft));
        assert_eq!(direction_for(&plan.rows[0], SyncSide::Right), Some(SyncDecision::CopyLeftToRight));
        let _ = fs::remove_dir_all(left.parent().unwrap());
    }

    #[test]
    fn reconciliation_handles_fifty_five_thousand_rows() {
        let (left, right) = temp_roots("scale");
        let items = (0..55_000).map(|i| photo(&left, &format!("{i}.jpg"), &"a".repeat(64))).collect();
        let left_scan = ScanResult { items, issues: Vec::new() };
        let right_scan = ScanResult { items: Vec::new(), issues: Vec::new() };
        let plan = build_sync_plan(&left, &right, &left_scan, &right_scan, SyncMode::Review).unwrap();
        assert_eq!(plan.rows.len(), 55_000);
        assert!(plan_sync_actions(&plan).is_empty());
        let _ = fs::remove_dir_all(left.parent().unwrap());
    }
}
