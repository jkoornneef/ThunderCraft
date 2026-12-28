use crate::cache_db::{
    BackupLink, LibraryRoot, PhotoCache,
};
use crate::photo_library::{
    fingerprint_file, ScanItem, ScanItemKind, ScanResult,
};
use crate::photo_safety::{apply_action, ApplyReport, SafetyResult};
use crate::photo_sync::{SyncAction, SyncActionKind};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DuplicatePolicy {
    Eligible,
    ProtectedBackup,
    ProtectedFolder,
    ProtectedBoth,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicateMember {
    pub path: PathBuf,
    pub root_key: String,
    pub relative_path: String,
    pub file_hash: String,
    pub file_size: i64,
    pub modified_nanos: i64,
    pub sidecar: Option<ScanItem>,
    pub policy: DuplicatePolicy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicateGroup {
    pub file_hash: String,
    pub members: Vec<DuplicateMember>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicateRemovalPlan {
    pub file_hash: String,
    pub keeper: PathBuf,
    pub removals: Vec<PathBuf>,
    pub sidecar_removals: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupCoverageStatus {
    Found,
    Missing,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupCoverageMember {
    pub source: PathBuf,
    pub counterpart: Option<PathBuf>,
    pub status: BackupCoverageStatus,
}

fn norm(path: &Path) -> String {
    crate::cache_db::norm_key(&path.display().to_string())
}

fn root_is_backup(
    root_key: &str,
    roots: &[LibraryRoot],
    links: &[BackupLink],
) -> bool {
    let role = roots.iter()
        .find(|root| root.root_key == root_key)
        .map(|root| root.role.to_lowercase());
    match role.as_deref() {
        Some("backup") => true,
        Some("equivalent") => true,
        _ => {
            for link in links {
                if link.first_root_key == root_key || link.second_root_key == root_key {
                    if link.relationship.to_lowercase().replace('_', "-") == "equivalent-backups" {
                        return true;
                    }
                }
            }
            false
        }
    }
}

fn linked_backup_roots(root_key: &str, links: &[BackupLink]) -> Vec<String> {
    let mut result = Vec::new();
    for link in links {
        if link.first_root_key == root_key {
            result.push(link.second_root_key.clone());
        } else if link.second_root_key == root_key {
            result.push(link.first_root_key.clone());
        }
    }
    result.sort();
    result.dedup();
    result
}

pub fn find_exact_duplicates(
    result: &ScanResult,
    roots: &[LibraryRoot],
    links: &[BackupLink],
    protected_folders: &[PathBuf],
) -> Vec<DuplicateGroup> {
    let mut photos: BTreeMap<String, Vec<ScanItem>> = BTreeMap::new();
    let mut sidecars: BTreeMap<(String, String), ScanItem> = BTreeMap::new();

    for item in &result.items {
        match item.kind {
            ScanItemKind::Photo if item.file_hash.len() == 64 => {
                photos.entry(item.file_hash.clone()).or_default().push(item.clone());
            }
            ScanItemKind::Sidecar => {
                sidecars.insert((item.root_key.clone(), item.relative_path.to_lowercase()), item.clone());
            }
            _ => {}
        }
    }

    photos.into_iter()
        .filter(|(_, members)| members.len() > 1)
        .map(|(file_hash, photo_items)| {
            let mut members = Vec::new();
            for photo in photo_items {
                let backup_protected = root_is_backup(&photo.root_key, roots, links);
                let folder_protected = protected_folders.iter().any(|folder| {
                    let folder_key = norm(folder);
                    let photo_key = norm(&photo.path);
                    photo_key == folder_key
                        || photo_key.starts_with(&format!("{folder_key}\\"))
                });
                let policy = match (backup_protected, folder_protected) {
                    (true, true) => DuplicatePolicy::ProtectedBoth,
                    (true, false) => DuplicatePolicy::ProtectedBackup,
                    (false, true) => DuplicatePolicy::ProtectedFolder,
                    (false, false) => DuplicatePolicy::Eligible,
                };
                let stem_key = photo.relative_path
                    .rsplit_once('.')
                    .map(|(stem, _)| stem.to_lowercase())
                    .unwrap_or_else(|| photo.relative_path.to_lowercase());
                let sidecar_relative = format!("{stem_key}.txt");
                let sidecar = sidecars.get(&(photo.root_key.clone(), sidecar_relative))
                    .cloned();
                members.push(DuplicateMember {
                    path: photo.path,
                    root_key: photo.root_key,
                    relative_path: photo.relative_path,
                    file_hash: photo.file_hash,
                    file_size: photo.file_size,
                    modified_nanos: photo.modified_nanos,
                    sidecar,
                    policy,
                });
            }
            members.sort_by(|a, b| a.path.display().to_string().to_lowercase()
                .cmp(&b.path.display().to_string().to_lowercase()));
            DuplicateGroup { file_hash, members }
        })
        .collect()
}

pub fn plan_duplicate_removal(
    group: &DuplicateGroup,
    keeper: &Path,
    removals: &[PathBuf],
    protected_opt_in: bool,
) -> Result<DuplicateRemovalPlan, String> {
    if removals.is_empty() {
        return Err("duplicate removal needs at least one explicitly selected removal".to_string());
    }
    if !group.members.iter().any(|member| member.path == *keeper) {
        return Err("keeper is not a member of this duplicate group".to_string());
    }
    if removals.iter().any(|path| path == keeper) {
        return Err("keeper cannot also be selected for removal".to_string());
    }
    if removals.len() >= group.members.len() {
        return Err("duplicate removal cannot remove every copy".to_string());
    }

    for removal in removals {
        let member = group.members.iter()
            .find(|member| member.path == *removal)
            .ok_or_else(|| format!("removal is not in the duplicate group: {}", removal.display()))?;
        match member.policy {
            DuplicatePolicy::Eligible => {}
            DuplicatePolicy::ProtectedBackup
            | DuplicatePolicy::ProtectedFolder
            | DuplicatePolicy::ProtectedBoth => {
                if !protected_opt_in {
                    return Err(format!(
                        "protected duplicate requires explicit opt-in: {}",
                        removal.display()
                    ));
                }
            }
        }
    }
    let keeper_member = group.members.iter()
        .find(|member| member.path == *keeper)
        .ok_or_else(|| "keeper disappeared".to_string())?;
    if !keeper_member.path.is_file() {
        return Err(format!("keeper disappeared: {}", keeper.display()));
    }
    if let Some(fingerprint) = fingerprint_file(&keeper_member.path, ScanItemKind::Photo, None) {
        if fingerprint.file_hash != group.file_hash {
            return Err(format!("keeper changed since the duplicate scan: {}", keeper.display()));
        }
    } else {
        return Err(format!("cannot revalidate keeper: {}", keeper.display()));
    }

    Ok(DuplicateRemovalPlan {
        file_hash: group.file_hash.clone(),
        keeper: keeper.to_path_buf(),
        removals: removals.to_vec(),
        sidecar_removals: Vec::new(),
    })
}

pub fn add_explicit_sidecar_removals(
    plan: &mut DuplicateRemovalPlan,
    group: &DuplicateGroup,
) -> Result<(), String> {
    let mut sidecars = Vec::new();
    for removal in &plan.removals {
        let member = group.members.iter()
            .find(|member| member.path == *removal)
            .ok_or_else(|| format!("removal is not in duplicate group: {}", removal.display()))?;
        if let Some(sidecar) = &member.sidecar {
            let shared_by_keeper = group.members.iter()
                .filter(|other| other.path != *removal)
                .any(|other| other.sidecar.as_ref().map(|other_sidecar| other_sidecar.path == sidecar.path).unwrap_or(false));
            if !shared_by_keeper && !sidecars.contains(&sidecar.path) {
                sidecars.push(sidecar.path.clone());
            }
        }
    }
    plan.sidecar_removals = sidecars;
    Ok(())
}

pub fn find_backup_coverage(
    result: &ScanResult,
    roots: &[LibraryRoot],
    links: &[BackupLink],
) -> Vec<BackupCoverageMember> {
    let mut out = Vec::new();
    let photos: Vec<&ScanItem> = result.items.iter()
        .filter(|item| item.kind == ScanItemKind::Photo)
        .collect();
    for source in &photos {
        let counterparts = linked_backup_roots(&source.root_key, links);
        for counterpart_root in counterparts {
            let counterpart_root_path = roots.iter()
                .find(|root| root.root_key == counterpart_root)
                .map(|root| PathBuf::from(&root.root_path));
            let counterpart = photos.iter()
                .find(|candidate|
                    candidate.root_key == counterpart_root
                        && candidate.file_hash == source.file_hash
                )
                .map(|candidate| candidate.path.clone());
            let status = if let Some(path) = counterpart_root_path {
                if path.is_dir() {
                    if counterpart.is_some() {
                        BackupCoverageStatus::Found
                    } else {
                        BackupCoverageStatus::Missing
                    }
                } else {
                    BackupCoverageStatus::Unavailable
                }
            } else {
                BackupCoverageStatus::Unavailable
            };
            out.push(BackupCoverageMember {
                source: source.path.clone(),
                counterpart,
                status,
            });
        }
    }
    out.sort_by(|a, b| a.source.display().to_string().to_lowercase()
        .cmp(&b.source.display().to_string().to_lowercase()));
    out
}

pub fn apply_duplicate_removal(
    plan: &DuplicateRemovalPlan,
    group: &DuplicateGroup,
    cache: Option<&PhotoCache>,
    confirmed: bool,
) -> ApplyReport {
    let mut results = Vec::new();
    let mut completed = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;

    for (index, removal) in plan.removals.iter().enumerate() {
        let member = match group.members.iter().find(|member| member.path == *removal) {
            Some(member) => member,
            None => {
                failed += 1;
                results.push(SafetyResult {
                    action_index: index,
                    status: "failed".to_string(),
                    source: None,
                    destination: removal.clone(),
                    quarantine_path: None,
                    message: "removal is not in the duplicate group".to_string(),
                });
                continue;
            }
        };
        if !confirmed {
            skipped += 1;
            results.push(SafetyResult {
                action_index: index,
                status: "skipped".to_string(),
                source: None,
                destination: removal.clone(),
                quarantine_path: None,
                message: "duplicate removal requires explicit confirmation".to_string(),
            });
            continue;
        }
        match fingerprint_file(removal, ScanItemKind::Photo, None) {
            Some(fingerprint) if fingerprint.file_hash == plan.file_hash => {}
            Some(_) => {
                failed += 1;
                results.push(SafetyResult {
                    action_index: index,
                    status: "failed".to_string(),
                    source: None,
                    destination: removal.clone(),
                    quarantine_path: None,
                    message: "duplicate changed since the review".to_string(),
                });
                continue;
            }
            None => {
                failed += 1;
                results.push(SafetyResult {
                    action_index: index,
                    status: "failed".to_string(),
                    source: None,
                    destination: removal.clone(),
                    quarantine_path: None,
                    message: "duplicate disappeared or cannot be read".to_string(),
                });
                continue;
            }
        }
        let action = SyncAction {
            kind: SyncActionKind::QuarantineDelete,
            source: None,
            destination: removal.clone(),
            relative_path: member.relative_path.clone(),
            expected_hash: Some(plan.file_hash.clone()),
            destination_hash: None,
        };
        match apply_action(&action) {
            Ok(quarantine) => {
                completed += 1;
                if let Some(cache) = cache {
                    let _ = cache.remove(removal);
                }
                results.push(SafetyResult {
                    action_index: index,
                    status: "completed".to_string(),
                    source: None,
                    destination: removal.clone(),
                    quarantine_path: quarantine,
                    message: "duplicate quarantined".to_string(),
                });
            }
            Err(error) => {
                failed += 1;
                results.push(SafetyResult {
                    action_index: index,
                    status: "failed".to_string(),
                    source: None,
                    destination: removal.clone(),
                    quarantine_path: None,
                    message: error,
                });
            }
        }
    }

    for (offset, sidecar) in plan.sidecar_removals.iter().enumerate() {
        if !confirmed {
            skipped += 1;
            results.push(SafetyResult {
                action_index: plan.removals.len() + offset,
                status: "skipped".to_string(),
                source: None,
                destination: sidecar.clone(),
                quarantine_path: None,
                message: "sidecar removal requires explicit confirmation".to_string(),
            });
            continue;
        }
        let action = SyncAction {
            kind: SyncActionKind::QuarantineDelete,
            source: None,
            destination: sidecar.clone(),
            relative_path: sidecar.file_name().unwrap_or_default().to_string_lossy().to_string(),
            expected_hash: fingerprint_file(sidecar, ScanItemKind::Sidecar, None)
                .map(|fingerprint| fingerprint.file_hash),
            destination_hash: None,
        };
        match apply_action(&action) {
            Ok(quarantine) => {
                completed += 1;
                results.push(SafetyResult {
                    action_index: plan.removals.len() + offset,
                    status: "completed".to_string(),
                    source: None,
                    destination: sidecar.clone(),
                    quarantine_path: quarantine,
                    message: "sidecar quarantined".to_string(),
                });
            }
            Err(error) => {
                failed += 1;
                results.push(SafetyResult {
                    action_index: plan.removals.len() + offset,
                    status: "failed".to_string(),
                    source: None,
                    destination: sidecar.clone(),
                    quarantine_path: None,
                    message: error,
                });
            }
        }
    }
    ApplyReport { results, completed, failed, skipped }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::photo_library::ScanIssue;

    fn photo(root: &Path, relative: &str, hash: &str) -> ScanItem {
        ScanItem {
            path: root.join(relative),
            root_path: root.to_path_buf(),
            root_key: crate::cache_db::norm_key(&root.display().to_string()),
            relative_path: relative.to_string(),
            kind: ScanItemKind::Photo,
            file_hash: hash.to_string(),
            file_size: 100,
            modified_nanos: 1,
        }
    }

    #[test]
    fn backup_counterpart_is_protected_and_primary_duplicates_remain_eligible() {
        let primary = Path::new(r"C:\Photos");
        let backup = Path::new(r"F:\Photos");
        let hash = "a".repeat(64);
        let result = ScanResult {
            items: vec![
                photo(primary, r"2002\a.jpg", &hash),
                photo(primary, r"2002\vacation\a.jpg", &hash),
                photo(backup, r"2002\a.jpg", &hash),
            ],
            issues: Vec::<ScanIssue>::new(),
        };
        let roots = vec![
            LibraryRoot { root_key: crate::cache_db::norm_key(r"C:\Photos"), root_path: r"C:\Photos".to_string(), role: "primary".to_string(), ..Default::default() },
            LibraryRoot { root_key: crate::cache_db::norm_key(r"F:\Photos"), root_path: r"F:\Photos".to_string(), role: "backup".to_string(), ..Default::default() },
        ];
        let links = vec![BackupLink {
            first_root_key: crate::cache_db::norm_key(r"C:\Photos"),
            second_root_key: crate::cache_db::norm_key(r"F:\Photos"),
            relationship: "primary-backup".to_string(),
            updated_secs: 1,
        }];
        let groups = find_exact_duplicates(&result, &roots, &links, &[]);
        assert_eq!(groups.len(), 1);
        let members = &groups[0].members;
        assert_eq!(members.iter().filter(|member| member.policy == DuplicatePolicy::Eligible).count(), 2);
        assert_eq!(members.iter().filter(|member| member.policy == DuplicatePolicy::ProtectedBackup).count(), 1);
    }

    #[test]
    fn duplicate_plan_requires_keeper_and_rejects_remove_all() {
        let primary = Path::new(r"C:\Photos");
        let hash = "b".repeat(64);
        let first = photo(primary, r"2002\a.jpg", &hash);
        let second = photo(primary, r"2002\vacation\a.jpg", &hash);
        let group = DuplicateGroup {
            file_hash: hash,
            members: vec![
                DuplicateMember {
                    path: first.path,
                    root_key: first.root_key,
                    relative_path: first.relative_path,
                    file_hash: first.file_hash,
                    file_size: first.file_size,
                    modified_nanos: first.modified_nanos,
                    sidecar: None,
                    policy: DuplicatePolicy::Eligible,
                },
                DuplicateMember {
                    path: second.path,
                    root_key: second.root_key,
                    relative_path: second.relative_path,
                    file_hash: second.file_hash,
                    file_size: second.file_size,
                    modified_nanos: second.modified_nanos,
                    sidecar: None,
                    policy: DuplicatePolicy::Eligible,
                },
            ],
        };
        assert!(plan_duplicate_removal(
            &group,
            &group.members[0].path,
            &[],
            false,
        ).is_err());
        assert!(plan_duplicate_removal(
            &group,
            &group.members[0].path,
            &[group.members[0].path.clone(), group.members[1].path.clone()],
            false,
        ).is_err());
    }

    #[test]
    fn protected_folder_requires_explicit_opt_in() {
        let root = std::env::temp_dir().join(format!(
            "thundercraft-duplicates-protected-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
        ));
        let print_root = root.join("Print");
        std::fs::create_dir_all(&print_root).unwrap();
        let first_path = root.join("a.jpg");
        let second_path = print_root.join("a.jpg");
        std::fs::write(&first_path, b"a").unwrap();
        std::fs::write(&second_path, b"a").unwrap();
        let hash = crate::cache_db::file_hash_hex(&first_path).unwrap();
        let first = photo(&root, r"a.jpg", &hash);
        let second = photo(&root, r"Print\a.jpg", &hash);
        let first_member = DuplicateMember {
            path: first_path.clone(),
            root_key: first.root_key,
            relative_path: first.relative_path,
            file_hash: hash.clone(),
            file_size: 1,
            modified_nanos: 1,
            sidecar: None,
            policy: DuplicatePolicy::Eligible,
        };
        let second_member = DuplicateMember {
            path: second_path,
            root_key: second.root_key,
            relative_path: second.relative_path,
            file_hash: hash.clone(),
            file_size: 1,
            modified_nanos: 1,
            sidecar: None,
            policy: DuplicatePolicy::ProtectedFolder,
        };
        let group = DuplicateGroup {
            file_hash: hash,
            members: vec![first_member, second_member],
        };
        assert!(plan_duplicate_removal(
            &group,
            &group.members[0].path,
            &[group.members[1].path.clone()],
            false,
        ).is_err());
        let result = plan_duplicate_removal(
            &group,
            &group.members[0].path,
            &[group.members[1].path.clone()],
            true,
        );
        assert!(result.is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shared_sidecar_is_not_added_for_removal() {
        let root = std::env::temp_dir().join(format!(
            "thundercraft-duplicates-sidecar-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let jpg = root.join("a.jpg");
        let png = root.join("a.png");
        let sidecar = root.join("a.txt");
        std::fs::write(&jpg, b"same").unwrap();
        std::fs::write(&png, b"same").unwrap();
        std::fs::write(&sidecar, b"description").unwrap();
        let hash = crate::cache_db::file_hash_hex(&jpg).unwrap();
        let sidecar_item = ScanItem {
            path: sidecar.clone(),
            root_path: root.clone(),
            root_key: crate::cache_db::norm_key(&root.display().to_string()),
            relative_path: "a.txt".to_string(),
            kind: ScanItemKind::Sidecar,
            file_hash: crate::cache_db::file_hash_hex(&sidecar).unwrap(),
            file_size: 11,
            modified_nanos: 1,
        };
        let member_one = DuplicateMember {
            path: jpg,
            root_key: crate::cache_db::norm_key(&root.display().to_string()),
            relative_path: "a.jpg".to_string(),
            file_hash: hash.clone(),
            file_size: 4,
            modified_nanos: 1,
            sidecar: Some(sidecar_item.clone()),
            policy: DuplicatePolicy::Eligible,
        };
        let member_two = DuplicateMember {
            path: png,
            root_key: crate::cache_db::norm_key(&root.display().to_string()),
            relative_path: "a.png".to_string(),
            file_hash: hash.clone(),
            file_size: 4,
            modified_nanos: 1,
            sidecar: Some(sidecar_item),
            policy: DuplicatePolicy::Eligible,
        };
        let group = DuplicateGroup {
            file_hash: hash,
            members: vec![member_one.clone(), member_two.clone()],
        };
        let mut plan = DuplicateRemovalPlan {
            file_hash: group.file_hash.clone(),
            keeper: member_two.path.clone(),
            removals: vec![member_one.path.clone()],
            sidecar_removals: Vec::new(),
        };
        add_explicit_sidecar_removals(&mut plan, &group).unwrap();
        assert!(plan.sidecar_removals.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn backup_coverage_marks_found_missing_and_unavailable() {
        let temp = std::env::temp_dir().join(format!(
            "thundercraft-duplicates-coverage-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
        ));
        let primary = temp.join("primary");
        let backup = temp.join("backup");
        std::fs::create_dir_all(&primary).unwrap();
        let hash = "d".repeat(64);
        let result = ScanResult {
            items: vec![photo(&primary, r"2002\a.jpg", &hash)],
            issues: Vec::<ScanIssue>::new(),
        };
        let roots = vec![
            LibraryRoot { root_key: crate::cache_db::norm_key(&primary.display().to_string()), root_path: primary.display().to_string(), role: "primary".to_string(), ..Default::default() },
            LibraryRoot { root_key: crate::cache_db::norm_key(&backup.display().to_string()), root_path: backup.display().to_string(), role: "backup".to_string(), ..Default::default() },
        ];
        let links = vec![BackupLink {
            first_root_key: roots[0].root_key.clone(),
            second_root_key: roots[1].root_key.clone(),
            relationship: "primary-backup".to_string(),
            updated_secs: 1,
        }];
        let coverage = find_backup_coverage(&result, &roots, &links);
        assert_eq!(coverage.len(), 1);
        assert_eq!(coverage[0].status, BackupCoverageStatus::Unavailable);
        std::fs::create_dir_all(&backup).unwrap();
        let coverage = find_backup_coverage(&result, &roots, &links);
        assert_eq!(coverage[0].status, BackupCoverageStatus::Missing);
        let _ = std::fs::remove_dir_all(&temp);
    }
}
