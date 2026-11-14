//! Process liveness and ancestry by pid.
//!
//! A recycled pid reads as alive, which errs on the safe side: a lock naming it keeps blocking.

use std::collections::{HashMap, HashSet};

/// Whether a process with this pid exists. Pid 0 is never alive.
pub fn is_alive(pid: u32) -> bool {
    pid != 0 && imp::is_alive(pid)
}

/// One running process: its parent pid and executable name (e.g. `claude.exe`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcInfo {
    pub parent: u32,
    pub name: String,
}

fn parents(table: &HashMap<u32, ProcInfo>) -> HashMap<u32, u32> {
    table.iter().map(|(pid, p)| (*pid, p.parent)).collect()
}

/// The pids of this process's parent, grandparent, and so on, nearest first. Stops at a parent
/// pid that was reused (see [`walk_started`]).
pub fn ancestors() -> Vec<u32> {
    walk_started(
        std::process::id(),
        &parents(&imp::process_table()),
        imp::start_time,
    )
}

/// The nearest ancestor whose executable name starts with `prefix` (case-insensitive), else the
/// parent.
pub fn ancestor_named(prefix: &str) -> Option<u32> {
    let table = imp::process_table();
    pick_ancestor(
        &walk_started(std::process::id(), &parents(&table), imp::start_time),
        &table,
        prefix,
    )
}

/// [`walk_ancestors`], but stops at a parent that started after its child: the real parent has
/// exited and its pid now belongs to an unrelated process. When the child's start time is
/// unknown nothing is checked; when only the parent's is unknown the walk stops.
pub fn walk_started(
    start: u32,
    parents: &HashMap<u32, u32>,
    started: impl Fn(u32) -> Option<u64>,
) -> Vec<u32> {
    let mut out = Vec::new();
    let mut child_start = started(start);
    for parent in walk_ancestors(start, parents) {
        let parent_start = started(parent);
        if let Some(c) = child_start
            && parent_start.is_none_or(|p| p > c)
        {
            break;
        }
        out.push(parent);
        child_start = parent_start;
    }
    out
}

pub fn pick_ancestor(chain: &[u32], table: &HashMap<u32, ProcInfo>, prefix: &str) -> Option<u32> {
    let prefix = prefix.to_ascii_lowercase();
    chain
        .iter()
        .copied()
        .find(|pid| {
            table
                .get(pid)
                .is_some_and(|p| p.name.to_ascii_lowercase().starts_with(&prefix))
        })
        .or_else(|| chain.first().copied())
}

/// Follows `parents` from `start` (exclusive), stopping at pid 0, unknown pids or a cycle.
pub fn walk_ancestors(start: u32, parents: &HashMap<u32, u32>) -> Vec<u32> {
    let mut seen = HashSet::from([start]);
    let mut out = Vec::new();
    let mut cur = start;
    while let Some(&parent) = parents.get(&cur) {
        if parent == 0 || !seen.insert(parent) {
            break;
        }
        out.push(parent);
        cur = parent;
    }
    out
}

#[cfg(windows)]
mod imp {
    use std::collections::HashMap;

    use super::ProcInfo;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, FILETIME, GetLastError, INVALID_HANDLE_VALUE,
        STILL_ACTIVE,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    pub fn is_alive(pid: u32) -> bool {
        // SAFETY: plain Win32 calls; the handle is closed before returning.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                // Protected processes refuse even limited queries but do exist.
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut code);
            CloseHandle(handle);
            // A process that exited with code 259 reads as alive; acceptable.
            ok == 0 || code == STILL_ACTIVE as u32
        }
    }

    /// Creation time as a FILETIME (100 ns ticks since 1601).
    pub fn start_time(pid: u32) -> Option<u64> {
        // SAFETY: plain Win32 calls; the handle is closed before returning.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let mut times: [FILETIME; 4] = std::mem::zeroed();
            let [created, exited, kernel, user] = &mut times;
            let ok = GetProcessTimes(handle, created, exited, kernel, user);
            CloseHandle(handle);
            (ok != 0).then(|| {
                (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime)
            })
        }
    }

    pub fn process_table() -> HashMap<u32, ProcInfo> {
        let mut map = HashMap::new();
        // SAFETY: the snapshot handle is checked and closed; the entry struct is sized per the API.
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return map;
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snap, &mut entry) != 0 {
                loop {
                    let len = entry
                        .szExeFile
                        .iter()
                        .position(|c| *c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    map.insert(
                        entry.th32ProcessID,
                        ProcInfo {
                            parent: entry.th32ParentProcessID,
                            name: String::from_utf16_lossy(&entry.szExeFile[..len]),
                        },
                    );
                    if Process32NextW(snap, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }
        map
    }
}

#[cfg(unix)]
mod imp {
    use std::collections::HashMap;

    use super::ProcInfo;
    use std::process::Command;

    pub fn is_alive(pid: u32) -> bool {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: signal 0 only checks for existence and permission.
        let rc = unsafe { libc::kill(pid, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    /// Start time in clock ticks since boot, from `/proc/<pid>/stat` (Linux). `None` elsewhere
    /// (macOS has no `/proc`), which disables the reused-pid check.
    pub fn start_time(pid: u32) -> Option<u64> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The command name is parenthesized and may contain spaces; field 22 is the start time.
        let rest = &stat[stat.rfind(')')? + 1..];
        rest.split_whitespace().nth(19)?.parse().ok()
    }

    pub fn process_table() -> HashMap<u32, ProcInfo> {
        let mut map = HashMap::new();
        let Ok(out) = Command::new("ps")
            .args(["-A", "-o", "pid=,ppid=,comm="])
            .output()
        else {
            return map;
        };
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut it = line.split_whitespace();
            let pid = it.next().and_then(|s| s.parse::<u32>().ok());
            let ppid = it.next().and_then(|s| s.parse::<u32>().ok());
            let comm = it.collect::<Vec<_>>().join(" ");
            if let (Some(pid), Some(parent)) = (pid, ppid) {
                // macOS prints the full path.
                let name = comm.rsplit('/').next().unwrap_or_default().to_string();
                map.insert(pid, ProcInfo { parent, name });
            }
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_is_alive_and_exited_child_is_not() {
        assert!(is_alive(std::process::id()));
        assert!(!is_alive(0));
        let mut child = std::process::Command::new("git")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        // `child` still holds its handle, so Windows can't recycle the pid yet.
        assert!(!is_alive(pid));
        drop(child);
        assert!(!is_alive(u32::MAX - 1));
    }

    #[test]
    fn ancestors_include_parent() {
        let a = ancestors();
        assert!(!a.is_empty());
        assert!(!a.contains(&std::process::id()));
        assert!(is_alive(a[0]));
    }

    #[test]
    fn picks_named_ancestor_else_parent() {
        let p = |parent: u32, name: &str| ProcInfo {
            parent,
            name: name.into(),
        };
        let table = HashMap::from([(3, p(2, "sh.exe")), (2, p(1, "Claude.exe")), (1, p(0, "x"))]);
        assert_eq!(pick_ancestor(&[3, 2, 1], &table, "claude"), Some(2));
        assert_eq!(pick_ancestor(&[3, 1], &table, "claude"), Some(3));
        assert_eq!(pick_ancestor(&[], &table, "claude"), None);
        assert!(imp::process_table().contains_key(&std::process::id()));
    }

    #[test]
    fn walk_stops_at_a_reused_parent_pid() {
        let parents = HashMap::from([(10, 9), (9, 8), (8, 7)]);
        let times = HashMap::from([(10, 500), (9, 400), (8, 900), (7, 100)]);
        // 8 started after its child 9, so it isn't 9's real parent.
        assert_eq!(
            walk_started(10, &parents, |p| times.get(&p).copied()),
            vec![9]
        );
        // An unknown parent time stops the walk; an unknown child time checks nothing.
        let partial = HashMap::from([(10, 500)]);
        assert_eq!(
            walk_started(10, &parents, |p| partial.get(&p).copied()),
            Vec::<u32>::new()
        );
        assert_eq!(walk_started(10, &parents, |_| None), vec![9, 8, 7]);
        if cfg!(any(windows, target_os = "linux")) {
            let me = imp::start_time(std::process::id()).unwrap();
            let parent = imp::start_time(ancestors()[0]).unwrap();
            assert!(parent <= me);
        }
    }

    #[test]
    fn walk_stops_on_cycles_and_zero() {
        let map = HashMap::from([(10, 9), (9, 8), (8, 10), (5, 0)]);
        assert_eq!(walk_ancestors(10, &map), vec![9, 8]);
        assert_eq!(walk_ancestors(5, &map), Vec::<u32>::new());
        assert_eq!(walk_ancestors(42, &map), Vec::<u32>::new());
    }
}
