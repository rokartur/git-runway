use crate::git;
use crate::index::Index;
use crate::share::{git_dir, parallel};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;

/// Whether `git status` has nothing to say about `wt`. False can be wrong: then git has to look itself.
pub fn is_clean(wt: &Path, id_len: usize) -> bool {
    std::thread::scope(|scope| {
        let untracked = scope.spawn(|| may_have_untracked(wt, id_len));
        let changed = git::git(wt, &["status", "--porcelain", "--untracked-files=no", "--ignore-submodules=none"]);
        !untracked.join().expect("a worker panicked") && changed.is_ok_and(|changed| changed.is_empty())
    })
}

/// `git clean -fd`, if there is something to delete.
pub fn clean(wt: &Path, id_len: usize) -> Result<()> {
    if may_have_untracked(wt, id_len) {
        git::git(wt, &["clean", "--quiet", "-fd"])?;
    }
    Ok(())
}

/// Whether something in `wt` may be neither tracked nor ignored. Also true when that cannot be found out.
fn may_have_untracked(wt: &Path, id_len: usize) -> bool {
    let Ok(names) = untracked(wt, id_len) else { return true };
    if names.is_empty() {
        return false;
    }
    let ignored = git::run(wt, &["check-ignore", "-z", "--stdin"], &[], Some(&names.join("\0")));
    !ignored.is_ok_and(|out| out.stdout.matches('\0').count() == names.len())
}

/// What is next to tracked files and is not tracked, ignored or not. Of a directory only the name.
/// `git status`, `git clean` and `git ls-files` read the same directories, but one at a time.
pub fn untracked(wt: &Path, id_len: usize) -> Result<Vec<String>> {
    let index = Index::read(&git_dir(wt)?.join("index"), id_len)?;
    let root = Path::new("");
    let mut dirs = vec![root];
    // The value: git has a directory there.
    let mut tracked = HashMap::from([(root, true)]);
    for entry in &index.entries {
        tracked.insert(&entry.path, false);
        for up in entry.path.ancestors().skip(1) {
            if tracked.insert(up, true).is_some() {
                break;
            }
            dirs.push(up);
        }
    }
    let found = parallel(dirs.len(), |at| {
        let entries = match std::fs::read_dir(wt.join(dirs[at])) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(vec![]),
            entries => entries?,
        };
        let mut names = vec![];
        for entry in entries {
            let entry = entry?;
            let path = dirs[at].join(entry.file_name());
            if tracked.get(path.as_path()) != Some(&entry.file_type()?.is_dir()) && path != Path::new(".git") {
                names.push(path.to_str().context("a name that is not UTF-8")?.to_string());
            }
        }
        Ok(names)
    });
    Ok(found.into_iter().collect::<Result<Vec<_>>>()?.concat())
}
