//! Worktree slots: small stable integers per worktree. The main checkout is 0; linked worktrees
//! get the lowest free integer >= 1, stored in `<admin dir>/grove-slot`. Git deletes the file with
//! the admin dir, so a slot frees itself however the worktree is removed.

use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};

pub const SLOT_FILE: &str = "grove-slot";
pub const CREATED_AT_FILE: &str = "grove-created-at";
/// In the git common dir. Kept empty: on Windows the lock is mandatory, so other handles can't
/// read a locked file.
pub const LOCK_FILE: &str = "grove.lock";

pub fn read_slot(admin_dir: &Path) -> Option<u32> {
    std::fs::read_to_string(admin_dir.join(SLOT_FILE))
        .ok()?
        .trim()
        .parse()
        .ok()
}

pub fn write_slot(admin_dir: &Path, slot: u32) -> Result<()> {
    fs_err::write(admin_dir.join(SLOT_FILE), format!("{slot}\n"))?;
    Ok(())
}

/// Unix seconds from `grove-created-at`.
pub fn read_created_at(admin_dir: &Path) -> Option<u64> {
    std::fs::read_to_string(admin_dir.join(CREATED_AT_FILE))
        .ok()?
        .trim()
        .parse()
        .ok()
}

pub fn write_created_at(admin_dir: &Path, at: SystemTime) -> Result<()> {
    let secs = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    fs_err::write(admin_dir.join(CREATED_AT_FILE), format!("{secs}\n"))?;
    Ok(())
}

/// When the worktree was created: `grove-created-at`, else the admin dir's mtime.
pub fn created_at(admin_dir: &Path) -> Option<SystemTime> {
    if let Some(secs) = read_created_at(admin_dir) {
        return Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs));
    }
    std::fs::metadata(admin_dir).ok()?.modified().ok()
}

/// In the git common dir, held while a removal claims a worktree. Separate from `grove.lock`, so a
/// removal never waits for a creation's `git worktree add` (checkout, LFS, post-checkout hooks).
pub const CLAIM_LOCK_FILE: &str = "grove-claim.lock";

/// An exclusive lock on a file, released on drop or process exit.
#[derive(Debug)]
pub struct FileLock {
    file: File,
}

impl FileLock {
    /// Says so on stderr when another process holds the lock, then waits for it.
    pub fn acquire(path: &Path) -> Result<FileLock> {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                crate::ui::info(format!(
                    "waiting for {} (held by another grove process)",
                    path.display()
                ));
                file.lock()
                    .with_context(|| format!("locking {}", path.display()))?;
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", path.display()));
            }
        }
        Ok(FileLock { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// `<common dir>/grove.lock`, held across slot allocation, `git worktree add` and the slot write.
#[derive(Debug)]
pub struct SlotLock {
    _lock: FileLock,
}

impl SlotLock {
    pub fn acquire(common_dir: &Path) -> Result<SlotLock> {
        Ok(SlotLock {
            _lock: FileLock::acquire(&common_dir.join(LOCK_FILE))?,
        })
    }
}

#[derive(Debug, Clone)]
pub struct SlotEntry {
    pub id: String,
    pub admin_dir: PathBuf,
    pub slot: Option<u32>,
    pub created_at: Option<u64>,
    pub mtime: Option<SystemTime>,
}

/// Every linked worktree's admin dir under `<common dir>/worktrees`.
pub fn scan(common_dir: &Path) -> Result<Vec<SlotEntry>> {
    let dir = common_dir.join("worktrees");
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let admin_dir = entry.path();
        out.push(SlotEntry {
            id: entry.file_name().to_string_lossy().into_owned(),
            slot: read_slot(&admin_dir),
            created_at: read_created_at(&admin_dir),
            mtime: entry.metadata().ok().and_then(|m| m.modified().ok()),
            admin_dir,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// Ids that must give up a slot shared with another worktree. The keeper is the one with the
/// older `grove-created-at`, else the older admin-dir mtime, else the smaller id. Slot 0 is
/// reserved for the main checkout, so a linked worktree holding it always loses.
pub fn duplicate_losers(entries: &[SlotEntry]) -> HashSet<String> {
    let mut losers = HashSet::new();
    let mut by_slot: std::collections::BTreeMap<u32, Vec<&SlotEntry>> = Default::default();
    for e in entries {
        if let Some(slot) = e.slot {
            if slot == 0 {
                losers.insert(e.id.clone());
            } else {
                by_slot.entry(slot).or_default().push(e);
            }
        }
    }
    for (_, mut group) in by_slot {
        if group.len() < 2 {
            continue;
        }
        group.sort_by(|a, b| {
            let created = |e: &SlotEntry| e.created_at.unwrap_or(u64::MAX);
            created(a)
                .cmp(&created(b))
                .then_with(|| match (a.mtime, b.mtime) {
                    (Some(x), Some(y)) => x.cmp(&y),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                })
                .then_with(|| a.id.cmp(&b.id))
        });
        for loser in &group[1..] {
            losers.insert(loser.id.clone());
        }
    }
    losers
}

pub fn lowest_free(used: &BTreeSet<u32>) -> u32 {
    (1..=u32::MAX)
        .find(|n| !used.contains(n))
        .expect("u32 slots exhausted")
}

/// Under the lock: clears slots of duplicate losers and returns the slots still in use.
fn settle(common_dir: &Path, _lock: &SlotLock) -> Result<(Vec<SlotEntry>, BTreeSet<u32>)> {
    let entries = scan(common_dir)?;
    let losers = duplicate_losers(&entries);
    let used = entries
        .iter()
        .filter(|e| !losers.contains(&e.id))
        .filter_map(|e| e.slot)
        .collect();
    let entries = entries
        .into_iter()
        .map(|mut e| {
            if losers.contains(&e.id) {
                e.slot = None;
            }
            e
        })
        .collect();
    Ok((entries, used))
}

/// The slot a worktree about to be created should get. Duplicate losers are reassigned first.
/// The caller holds `lock` across `git worktree add` and [`write_slot`].
pub fn allocate(common_dir: &Path, lock: &SlotLock) -> Result<u32> {
    let (entries, mut used) = settle(common_dir, lock)?;
    for e in entries.iter().filter(|e| e.slot.is_none()) {
        if read_slot(&e.admin_dir).is_some() {
            let slot = lowest_free(&used);
            write_slot(&e.admin_dir, slot)?;
            used.insert(slot);
        }
    }
    Ok(lowest_free(&used))
}

/// The slot of the worktree whose admin dir is `admin_dir`, assigning one under the lock if it
/// has none (or lost a duplicate).
pub fn ensure(common_dir: &Path, admin_dir: &Path) -> Result<u32> {
    let lock = SlotLock::acquire(common_dir)?;
    let (entries, used) = settle(common_dir, &lock)?;
    let me = entries
        .iter()
        .find(|e| crate::paths::eq(&e.admin_dir, admin_dir))
        .with_context(|| format!("{} is not a worktree admin dir", admin_dir.display()))?;
    if let Some(slot) = me.slot {
        return Ok(slot);
    }
    let slot = lowest_free(&used);
    write_slot(admin_dir, slot)?;
    Ok(slot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn entry(id: &str, slot: Option<u32>, created: Option<u64>, mtime: Option<u64>) -> SlotEntry {
        SlotEntry {
            id: id.into(),
            admin_dir: PathBuf::from(id),
            slot,
            created_at: created,
            mtime: mtime.map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s)),
        }
    }

    #[test]
    fn lowest_free_skips_used() {
        assert_eq!(lowest_free(&BTreeSet::new()), 1);
        assert_eq!(lowest_free(&BTreeSet::from([1, 2, 4])), 3);
        assert_eq!(lowest_free(&BTreeSet::from([2])), 1);
    }

    #[test]
    fn duplicate_rule() {
        let e = vec![
            entry("a", Some(1), Some(200), Some(1)),
            entry("b", Some(1), Some(100), Some(9)),
            entry("c", Some(2), None, Some(5)),
            entry("d", Some(2), None, Some(3)),
            entry("e", Some(3), None, None),
            entry("f", Some(3), None, None),
            entry("g", Some(0), None, None),
            entry("h", Some(4), None, None),
        ];
        let losers = duplicate_losers(&e);
        let mut l: Vec<_> = losers.into_iter().collect();
        l.sort();
        assert_eq!(l, vec!["a", "c", "f", "g"]);
    }

    #[test]
    fn ensure_and_allocate_on_real_worktrees() {
        let t = crate::testutil::TempRepo::new();
        let common = t.main().join(".git");
        t.add_worktree("one", "one");
        t.add_worktree("two", "two");
        let admin_one = common.join("worktrees").join("one");
        let admin_two = common.join("worktrees").join("two");

        assert_eq!(read_slot(&admin_one), None);
        assert_eq!(ensure(&common, &admin_two).unwrap(), 1);
        assert_eq!(ensure(&common, &admin_one).unwrap(), 2);
        assert_eq!(ensure(&common, &admin_two).unwrap(), 1);
        {
            let lock = SlotLock::acquire(&common).unwrap();
            assert_eq!(allocate(&common, &lock).unwrap(), 3);
        }

        // A copied slot: the worktree with the older created-at keeps it, the other is
        // reassigned on the next allocation.
        write_created_at(&admin_two, SystemTime::UNIX_EPOCH + Duration::from_secs(10)).unwrap();
        write_created_at(&admin_one, SystemTime::UNIX_EPOCH + Duration::from_secs(20)).unwrap();
        write_slot(&admin_one, 1).unwrap();
        let lock = SlotLock::acquire(&common).unwrap();
        assert_eq!(allocate(&common, &lock).unwrap(), 3);
        drop(lock);
        assert_eq!(read_slot(&admin_two), Some(1));
        assert_eq!(read_slot(&admin_one), Some(2));

        assert!(created_at(&admin_one).is_some());
        assert!(ensure(&common, &common.join("worktrees").join("nope")).is_err());
    }

    #[test]
    fn lock_excludes_second_handle() {
        let tmp = tempfile::tempdir().unwrap();
        let held = SlotLock::acquire(tmp.path()).unwrap();
        let other = File::options()
            .write(true)
            .open(tmp.path().join(LOCK_FILE))
            .unwrap();
        assert!(other.try_lock().is_err());
        drop(held);
        assert!(other.try_lock().is_ok());
    }
}
