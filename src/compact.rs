use crate::add::{interrupted, watch_signals};
use crate::git::{self, Repo};
use crate::index::Index;
use crate::share::{clone, flags, git_dir, nearest, parallel, FILE, PROGRAM};
use anyhow::{bail, ensure, Context, Result};
use rustix::fs::{renameat_with, unlinkat, AtFlags, RenameFlags, CWD};
use serde_json::{json, Value};
use std::fs::{File, Metadata};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Replaces the files of a worktree with clones of the same files in the nearest other checkout, so that
/// both use the disk space once. Without `yes` it only counts them.
pub fn compact(repo: &Repo, path: &Path, yes: bool) -> Result<Value> {
    let wt = Repo::discover(path)?;
    ensure!(wt.common == repo.common, "{} is a worktree of another repository", wt.root.display());
    let id_len = wt.head.as_ref().context("there is no commit yet")?.len() / 2;
    let index = Index::read(&git_dir(&wt.root)?.join("index"), id_len)?;
    let donors: Vec<PathBuf> = git::worktrees(repo)?.into_iter().map(|other| other.path).filter(|path| *path != wt.root).collect();
    let (donor, theirs) = nearest(&index, &donors, id_len).context("there is no other checkout to share files with")?;

    let tracked: Vec<&Path> = index
        .entries
        .iter()
        .zip(index.find_in(&theirs))
        .filter(|(entry, found)| found.is_some() && matches!(entry.mode, FILE | PROGRAM))
        .map(|(entry, _)| entry.path.as_path())
        .collect();
    let sizes = parallel(tracked.len(), |at| unshared(&donor.join(tracked[at]), &wt.root.join(tracked[at])));
    let found: Vec<(&Path, u64)> = tracked.into_iter().zip(sizes).filter_map(|(path, size)| Some((path, size?))).collect();
    let total = |files: &[(&Path, u64)]| json!({ "files": files.len(), "bytes": files.iter().map(|(_, size)| size).sum::<u64>() });
    let mut reply = json!({ "worktree": wt.root, "from": donor, "can_share": total(&found) });
    if !yes {
        reply["next"] = json!([format!("git airfield compact --yes {}   # close the programs that use it first", wt.root.display())]);
        return Ok(reply);
    }

    watch_signals()?;
    let results = parallel(found.len(), |at| {
        ensure!(!interrupted(), "interrupted");
        let target = wt.root.join(found[at].0);
        let part = target.with_file_name(format!(".airfield-{}-{at}", std::process::id()));
        replace(&donor.join(found[at].0), &target, &part)
    });
    // Every new file has another inode. Without this the next `git status` reads them all.
    wt.try_git(&["update-index", "-q", "--refresh"])?;
    let shared: Vec<(&Path, u64)> = found.iter().zip(&results).filter(|(_, result)| result.is_ok()).map(|(file, _)| *file).collect();
    let skipped = found.iter().zip(&results).filter_map(|((path, _), result)| {
        let why = result.as_ref().err()?;
        Some(json!({ "path": path, "why": format!("{why:#}") }))
    });
    reply["shared"] = total(&shared);
    reply["skipped"] = skipped.collect();
    Ok(reply)
}

/// The size of `to`, when it can become a clone of `from` and is not one yet.
fn unshared(from: &Path, to: &Path) -> Option<u64> {
    let (donor, old) = (from.symlink_metadata().ok()?, to.symlink_metadata().ok()?);
    let is_plain = |meta: &Metadata| meta.is_file() && meta.nlink() == 1 && flags(meta) == 0;
    let id = clone_id(from);
    let fits = is_plain(&donor) && is_plain(&old) && donor.len() == old.len() && (id.is_none() || id != clone_id(to));
    (fits && old.len() > 0).then_some(old.len())
}

/// Puts a clone of `from` in the place of `to`, which has the same bytes and keeps its mode and time.
fn replace(from: &Path, to: &Path, part: &Path) -> Result<()> {
    let old = to.symlink_metadata()?;
    clone(from, part)?;
    let ready = dress(part, to, &old).and_then(|()| swap(part, to));
    if ready.is_err() {
        std::fs::remove_file(part)?;
        return ready;
    }
    // The old file is at `part` now. If a program wrote to it since the comparison, or has it open, it goes back.
    let now = part.symlink_metadata()?;
    if now.modified()? == old.modified()? && now.len() == old.len() && remove_closed(part).is_ok() {
        return Ok(());
    }
    swap(part, to)?;
    std::fs::remove_file(part)?;
    bail!("a program is using it")
}

fn dress(part: &Path, to: &Path, old: &Metadata) -> Result<()> {
    ensure!(same_bytes(part, to)?, "the two differ");
    std::fs::set_permissions(part, old.permissions())?;
    Ok(File::open(part)?.set_modified(old.modified()?)?)
}

fn same_bytes(a: &Path, b: &Path) -> std::io::Result<bool> {
    let open = |path| Ok::<_, std::io::Error>(BufReader::with_capacity(1 << 17, File::open(path)?));
    let (mut a, mut b) = (open(a)?, open(b)?);
    loop {
        let (left, right) = (a.fill_buf()?, b.fill_buf()?);
        if left != right {
            return Ok(false);
        }
        let len = left.len();
        if len == 0 {
            return Ok(true);
        }
        a.consume(len);
        b.consume(len);
    }
}

fn swap(a: &Path, b: &Path) -> Result<()> {
    Ok(renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE)?)
}

/// On macOS this fails when a program has the file open.
fn remove_closed(path: &Path) -> std::io::Result<()> {
    // AT_NODELETEBUSY, which rustix has no name for.
    let flags = if cfg!(target_os = "macos") { AtFlags::from_bits_retain(0x4000) } else { AtFlags::empty() };
    Ok(unlinkat(CWD, path, flags)?)
}

/// APFS gives the same id to files that share all their blocks since one was cloned from the other.
#[cfg(target_os = "macos")]
fn clone_id(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut wanted = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: libc::ATTR_CMNEXT_CLONEID,
    };
    // The length of the reply in 4 bytes, then the id in 8.
    let mut reply = [0u8; 12];
    // SAFETY: the path ends with a NUL, and the sizes are those of the two buffers, which outlive the call.
    let code = unsafe {
        libc::getattrlist(
            path.as_ptr(),
            (&raw mut wanted).cast(),
            reply.as_mut_ptr().cast(),
            reply.len(),
            libc::FSOPT_ATTR_CMN_EXTENDED | libc::FSOPT_NOFOLLOW,
        )
    };
    (code == 0).then(|| u64::from_ne_bytes(reply[4..].try_into().unwrap()))
}

#[cfg(not(target_os = "macos"))]
fn clone_id(_: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_cannot_be_replaced_stays_and_leaves_nothing_behind() {
        let dir = std::env::temp_dir().join(format!("airfield-compact-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (other, to, part) = (dir.join("other"), dir.join("to"), dir.join("part"));
        std::fs::write(&other, "some").unwrap();
        std::fs::write(&to, "text").unwrap();
        // Other bytes, and another filesystem: on Linux the new file exists by the time that one refuses.
        for from in [&other, Path::new("/dev/null")] {
            assert!(replace(from, &to, &part).is_err());
            assert_eq!(std::fs::read_to_string(&to).unwrap(), "text");
            assert!(!part.exists());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
