//! `grove trust`: decide on a config file and save the answer.

use std::path::Path;

use anyhow::{Context as _, Result, bail};

use crate::config::{REPO_FILE, ROOT_FILE};
use crate::trust::{self, Kind, Level};
use crate::{paths, ui};

pub fn run(path: &Path) -> Result<()> {
    let cwd = std::env::current_dir().context("reading the current directory")?;
    let path = paths::absolutize(path, &cwd);
    let named = |f: &Path, name: &str| {
        f.file_name()
            .is_some_and(|n| paths::name_eq(&n.to_string_lossy(), name))
    };
    let files = if path.is_dir() {
        vec![path.join(ROOT_FILE), path.join(REPO_FILE)]
    } else {
        vec![path.clone()]
    };
    let mut found = false;
    for file in files.iter().filter(|f| f.is_file()) {
        let kind = if named(file, ROOT_FILE) {
            Kind::Root
        } else if named(file, REPO_FILE) {
            Kind::Repo
        } else {
            bail!("{} is not a {REPO_FILE} or {ROOT_FILE}", file.display());
        };
        found = true;
        let what = match trust::review(file, kind)? {
            Level::Deny => "denied",
            Level::TrustContents => "trusted until it changes:",
            Level::TrustForever => "trusted, even if it changes:",
        };
        ui::info(format!("{what} {}", file.display()));
    }
    if !found {
        bail!("no {REPO_FILE} or {ROOT_FILE} at {}", path.display());
    }
    Ok(())
}
