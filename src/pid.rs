//! Process liveness and ancestry by pid.
//!
//! A recycled pid reads as alive, which errs on the safe side: a lock naming it keeps blocking.

use std::collections::{HashMap, HashSet};

/// Whether a process with this pid exists. Pid 0 is never alive.
pub fn is_alive(pid: u32) -> bool {
    pid != 0 && imp::is_alive(pid)
}

/// The pids of this process's parent, grandparent, and so on, nearest first.
pub fn ancestors() -> Vec<u32> {
    walk_ancestors(std::process::id(), &imp::parent_map())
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

    pub fn parent_map() -> HashMap<u32, u32> {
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
                    map.insert(entry.th32ProcessID, entry.th32ParentProcessID);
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
    use std::process::Command;

    pub fn is_alive(pid: u32) -> bool {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: signal 0 only checks for existence and permission.
        let rc = unsafe { libc::kill(pid, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    pub fn parent_map() -> HashMap<u32, u32> {
        let mut map = HashMap::new();
        let Ok(out) = Command::new("ps").args(["-A", "-o", "pid=,ppid="]).output() else {
            return map;
        };
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut it = line.split_whitespace().map(|s| s.parse::<u32>());
            if let (Some(Ok(pid)), Some(Ok(ppid))) = (it.next(), it.next()) {
                map.insert(pid, ppid);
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
    fn walk_stops_on_cycles_and_zero() {
        let map = HashMap::from([(10, 9), (9, 8), (8, 10), (5, 0)]);
        assert_eq!(walk_ancestors(10, &map), vec![9, 8]);
        assert_eq!(walk_ancestors(5, &map), Vec::<u32>::new());
        assert_eq!(walk_ancestors(42, &map), Vec::<u32>::new());
    }
}
