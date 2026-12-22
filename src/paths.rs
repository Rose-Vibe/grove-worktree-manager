//! Path normalization and comparison, plus link (junction/symlink) detection and removal.

use std::io;
use std::path::{Component, Path, PathBuf, Prefix};

use anyhow::{Context, Result};

/// Converts git's `C:/x/y` to `C:\x\y` on Windows, strips `\\?\` where safe and drops
/// trailing separators. Purely lexical.
pub fn normalize(p: &Path) -> PathBuf {
    #[cfg(windows)]
    let p = PathBuf::from(p.to_string_lossy().replace('/', "\\"));
    #[cfg(not(windows))]
    let p = p.to_path_buf();
    let simplified = dunce::simplified(&p);
    simplified.components().collect()
}

/// `dunce::canonicalize`: resolves links and 8.3 names without producing `\\?\` paths.
pub fn canonicalize(p: &Path) -> Result<PathBuf> {
    dunce::canonicalize(p).with_context(|| format!("resolving {}", p.display()))
}

/// Canonicalizes if the path exists, else normalizes it lexically against `cwd`.
pub fn absolutize(p: &Path, cwd: &Path) -> PathBuf {
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    };
    if let Ok(c) = dunce::canonicalize(&joined) {
        return c;
    }
    let mut out = PathBuf::new();
    for comp in normalize(&joined).components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    out
}

/// A path as git should receive it on the command line.
pub fn to_git_string(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// A component for comparison. Verbatim prefixes (`\\?\C:`, `\\?\UNC\s\sh`), which `dunce`
/// keeps on paths too long to simplify, key the same as their plain forms.
fn component_key(c: &Component<'_>) -> String {
    let s = match c {
        Component::Prefix(p) => match p.kind() {
            Prefix::VerbatimDisk(d) | Prefix::Disk(d) => format!("{}:", char::from(d)),
            Prefix::VerbatimUNC(server, share) | Prefix::UNC(server, share) => format!(
                r"\\{}\{}",
                server.to_string_lossy(),
                share.to_string_lossy()
            ),
            _ => c.as_os_str().to_string_lossy().into_owned(),
        },
        _ => c.as_os_str().to_string_lossy().into_owned(),
    };
    if cfg!(windows) { s.to_lowercase() } else { s }
}

/// Path equality after normalization; case-insensitive on Windows.
pub fn eq(a: &Path, b: &Path) -> bool {
    let (a, b) = (normalize(a), normalize(b));
    let ac: Vec<_> = a.components().map(|c| component_key(&c)).collect();
    let bc: Vec<_> = b.components().map(|c| component_key(&c)).collect();
    ac == bc
}

/// Component-wise prefix test (`a/bc` does not start with `a/b`); case-insensitive on Windows.
/// A path starts with itself.
pub fn starts_with(path: &Path, base: &Path) -> bool {
    strip_prefix(path, base).is_some()
}

/// The remainder of `path` below `base`, using [`starts_with`]'s rules.
pub fn strip_prefix(path: &Path, base: &Path) -> Option<PathBuf> {
    let (path, base) = (normalize(path), normalize(base));
    let mut pc = path.components();
    for bc in base.components() {
        let next = pc.next()?;
        if component_key(&next) != component_key(&bc) {
            return None;
        }
    }
    Some(pc.collect())
}

/// Case-insensitive string comparison, used for worktree names and other dir names.
pub fn name_eq(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Where grove keeps per-user state: `%LOCALAPPDATA%\grove` on Windows; `$XDG_STATE_HOME/grove`
/// (default `~/.local/state/grove`) elsewhere.
pub fn state_dir() -> Option<PathBuf> {
    // A relative value would resolve inside whatever repo grove runs in.
    let env_dir = |k: &str| {
        std::env::var_os(k)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let base = if cfg!(windows) {
        env_dir("LOCALAPPDATA")?
    } else {
        env_dir("XDG_STATE_HOME").or_else(|| env_dir("HOME").map(|h| h.join(".local/state")))?
    };
    Some(base.join("grove"))
}

/// Windows reports a dir that a process has open, or uses as its cwd, as os error 5, 32 or 33.
pub fn is_in_use(e: &io::Error) -> bool {
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

/// `fs::rename`, retried up to 5 times 100 ms apart while the source is in use, since antivirus
/// and the search indexer hold dirs briefly.
pub fn rename_retry(from: &Path, to: &Path) -> io::Result<()> {
    let mut retries = 0;
    loop {
        match std::fs::rename(from, to) {
            Err(e) if is_in_use(&e) && retries < 5 => {
                retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            r => return r,
        }
    }
}

/// `fs::remove_dir_all` with the same in-use retry as [`rename_retry`]. Doesn't follow links.
pub fn remove_dir_all_retry(dir: &Path) -> io::Result<()> {
    let mut retries = 0;
    loop {
        match std::fs::remove_dir_all(dir) {
            Err(e) if is_in_use(&e) && retries < 5 => {
                retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            r => return r,
        }
    }
}

pub fn is_empty_dir(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut it| it.next().is_none())
}

/// Whether a dir entry is a link: a symlink or a junction. Every tree walk and delete in grove
/// uses this definition. It matches `std::fs::remove_dir_all`, which removes links without
/// following them but descends into other reparse points, such as cloud-files placeholders
/// (OneDrive), so walks must look inside those too.
pub fn is_link(ft: &std::fs::FileType) -> bool {
    ft.is_symlink()
}

/// A junction or symlink found inside a tree.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Link {
    pub path: PathBuf,
    pub target: Option<PathBuf>,
    /// Windows dir symlink or junction (removed with `remove_dir`).
    pub is_dir: bool,
}

/// Finds every junction and symlink under `root` without following any of them. The top-level
/// `.git` entry is skipped.
pub fn find_links(root: &Path) -> Result<Vec<Link>> {
    let git_entry = root.join(".git");
    let walker = walkdir::WalkDir::new(root)
        .follow_links(false)
        .min_depth(1)
        .into_iter()
        .filter_entry(|e| e.path() != git_entry);
    let mut links = Vec::new();
    for entry in walker {
        let entry = entry.with_context(|| format!("walking {}", root.display()))?;
        let ft = entry.file_type();
        if is_link(&ft) {
            links.push(Link {
                path: entry.path().to_path_buf(),
                target: std::fs::read_link(entry.path()).ok(),
                is_dir: is_dir_link(&ft),
            });
        }
    }
    links.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(links)
}

#[cfg(windows)]
fn is_dir_link(ft: &std::fs::FileType) -> bool {
    use std::os::windows::fs::FileTypeExt;
    ft.is_symlink_dir()
}

#[cfg(not(windows))]
fn is_dir_link(_ft: &std::fs::FileType) -> bool {
    false
}

/// Removes the link itself; its target is never touched.
pub fn remove_link(link: &Link) -> io::Result<()> {
    if link.is_dir {
        std::fs::remove_dir(&link.path)
    } else {
        std::fs::remove_file(&link.path)
    }
}

/// Removes every link under `root`, returning what was removed. Stops at the first failure.
pub fn unlink_all(root: &Path) -> Result<Vec<Link>> {
    let links = find_links(root)?;
    for link in &links {
        remove_link(link).with_context(|| format!("removing link {}", link.path.display()))?;
    }
    Ok(links)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_git_style_paths() {
        if cfg!(windows) {
            assert_eq!(normalize(Path::new("C:/a/b/")), PathBuf::from(r"C:\a\b"));
            assert_eq!(
                normalize(Path::new(r"\\?\C:\a\b")),
                PathBuf::from(r"C:\a\b")
            );
            assert!(eq(Path::new("C:/A/b"), Path::new(r"c:\a\B")));
        } else {
            assert_eq!(normalize(Path::new("/a/b/")), PathBuf::from("/a/b"));
            assert!(!eq(Path::new("/A/b"), Path::new("/a/b")));
        }
    }

    #[cfg(windows)]
    #[test]
    fn verbatim_prefixes_compare_like_plain_ones() {
        // Long enough that `dunce` keeps the `\\?\` prefix.
        let long = "d".repeat(150);
        let plain = PathBuf::from(format!(r"C:\{long}\{long}\x"));
        let verbatim = PathBuf::from(format!(r"\\?\c:\{long}\{long}\x"));
        assert!(normalize(&verbatim).to_string_lossy().starts_with(r"\\?\"));
        assert!(eq(&plain, &verbatim));
        assert!(starts_with(&verbatim, Path::new(r"C:\")));
        assert!(starts_with(
            &plain,
            &PathBuf::from(format!(r"\\?\C:\{long}"))
        ));
        assert_eq!(
            strip_prefix(&verbatim, &PathBuf::from(format!(r"C:\{long}"))).unwrap(),
            PathBuf::from(&long).join("x")
        );
        assert!(!eq(
            &plain,
            &PathBuf::from(format!(r"\\?\D:\{long}\{long}\x"))
        ));

        let unc = PathBuf::from(format!(r"\\server\share\{long}\{long}"));
        let verbatim_unc = PathBuf::from(format!(r"\\?\UNC\Server\share\{long}\{long}"));
        assert!(eq(&unc, &verbatim_unc));
        assert!(starts_with(&verbatim_unc, Path::new(r"\\server\share")));
    }

    #[test]
    fn prefix_is_component_wise() {
        let base = if cfg!(windows) {
            r"C:\r\worktrees"
        } else {
            "/r/worktrees"
        };
        let inside = if cfg!(windows) {
            r"C:\r\worktrees\x\src"
        } else {
            "/r/worktrees/x/src"
        };
        let sibling = if cfg!(windows) {
            r"C:\r\worktrees2\x"
        } else {
            "/r/worktrees2/x"
        };
        assert!(starts_with(Path::new(inside), Path::new(base)));
        assert!(starts_with(Path::new(base), Path::new(base)));
        assert!(!starts_with(Path::new(sibling), Path::new(base)));
        assert_eq!(
            strip_prefix(Path::new(inside), Path::new(base)).unwrap(),
            PathBuf::from("x").join("src")
        );
    }

    #[test]
    fn absolutize_resolves_dots_for_missing_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = canonicalize(tmp.path()).unwrap();
        let p = absolutize(Path::new("a/../b/./c"), &cwd);
        assert_eq!(p, cwd.join("b").join("c"));
        assert_eq!(absolutize(Path::new("."), &cwd), cwd);
    }

    fn make_dir_link(target: &Path, link: &Path) -> bool {
        #[cfg(windows)]
        {
            junction::create(target, link).is_ok()
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    // A cloud-files placeholder can't be created without a sync provider, so this covers the
    // definition from the link side: junctions and dir symlinks are links, plain dirs aren't.
    // Anything else (placeholders included) falls through to `is_symlink() == false`.
    #[test]
    fn is_link_covers_junctions_and_symlinks_only() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = canonicalize(tmp.path()).unwrap();
        let target = dir.join("target");
        let tree = dir.join("tree");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(tree.join("plain")).unwrap();
        assert!(make_dir_link(&target, &tree.join("junction")));
        #[cfg(windows)]
        let symlink = std::os::windows::fs::symlink_dir(&target, tree.join("symlink")).is_ok();
        #[cfg(unix)]
        let symlink = std::os::unix::fs::symlink(&target, tree.join("symlink")).is_ok();

        let mut seen = Vec::new();
        for entry in std::fs::read_dir(&tree).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let link = is_link(&entry.file_type().unwrap());
            assert_eq!(link, name != "plain", "{name}");
            seen.push(name);
        }
        seen.sort();
        let mut expected = vec!["junction", "plain"];
        if symlink {
            expected.push("symlink");
        }
        assert_eq!(seen, expected);
    }

    #[test]
    fn unlink_all_keeps_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = canonicalize(tmp.path()).unwrap();
        let target = dir.join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("keep.txt"), "keep").unwrap();

        let tree = dir.join("tree");
        std::fs::create_dir_all(tree.join(".git")).unwrap();
        std::fs::create_dir_all(tree.join("node_modules").join("pkg")).unwrap();
        assert!(make_dir_link(&target, &tree.join("top")));
        assert!(make_dir_link(
            &target,
            &tree.join("node_modules").join("nested")
        ));
        // Links inside .git are not ours to touch.
        assert!(make_dir_link(&target, &tree.join(".git").join("ignored")));

        let links = find_links(&tree).unwrap();
        assert_eq!(links.len(), 2, "{links:?}");
        assert!(links.iter().all(|l| l.target.is_some()));

        unlink_all(&tree).unwrap();
        assert!(!tree.join("top").exists());
        assert!(!tree.join("node_modules").join("nested").exists());
        assert!(tree.join(".git").join("ignored").exists());
        assert_eq!(
            std::fs::read_to_string(target.join("keep.txt")).unwrap(),
            "keep"
        );
        assert!(find_links(&tree).unwrap().is_empty());
    }

    #[test]
    fn file_symlinks_are_found_when_creatable() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = canonicalize(tmp.path()).unwrap();
        std::fs::write(dir.join("f.txt"), "x").unwrap();
        let tree = dir.join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(dir.join("f.txt"), tree.join("l")).is_ok();
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(dir.join("f.txt"), tree.join("l")).is_ok();
        if !made {
            return;
        }
        let links = find_links(&tree).unwrap();
        assert_eq!(links.len(), 1);
        assert!(!links[0].is_dir);
        unlink_all(&tree).unwrap();
        assert!(dir.join("f.txt").exists());
    }
}
