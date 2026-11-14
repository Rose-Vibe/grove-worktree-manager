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

/// The pids of this process's parent, grandparent, and so on, nearest first.
pub fn ancestors() -> Vec<u32> {
    walk_ancestors(std::process::id(), &parents(&imp::process_table()))
}

/// The nearest ancestor whose executable name starts with `prefix` (case-insensitive), else the
/// parent.
pub fn ancestor_named(prefix: &str) -> Option<u32> {
    let table = imp::process_table();
    pick_ancestor(
        &walk_ancestors(std::process::id(), &parents(&table)),
        &table,
        prefix,
    )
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
        CloseHandle, ERROR_ACCESS_DENIED, GetLastError, INVALID_HANDLE_VALUE, STILL_ACTIVE,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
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
    fn walk_stops_on_cycles_and_zero() {
        let map = HashMap::from([(10, 9), (9, 8), (8, 10), (5, 0)]);
        assert_eq!(walk_ancestors(10, &map), vec![9, 8]);
        assert_eq!(walk_ancestors(5, &map), Vec::<u32>::new());
        assert_eq!(walk_ancestors(42, &map), Vec::<u32>::new());
    }
}
