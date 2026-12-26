use crate::add::interrupted;
use crate::git;
use crate::index::{Entry, Index};
use anyhow::{ensure, Context, Result};
use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata, Permissions};
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

pub const FILE: u32 = 0o100644;
pub const PROGRAM: u32 = 0o100755;
const SYMLINK: u32 = 0o120000;

/// A directory with tracked files somewhere below it.
struct Dir<'a> {
    path: &'a Path,
    parent: usize,
    /// How many files and directories right in it lead to a tracked file.
    tracked: u64,
    /// The donor's directory holds what the checkout needs and nothing else.
    whole: bool,
}

/// Writes the files of HEAD, the commit `head`, into `wt`, which `git worktree add --no-checkout` made: clones of
/// those that the nearest of `donors` has, and git writes the rest. The `settings` are those of `wt`.
pub fn fill(wt: &Path, head: &str, donors: &[PathBuf], settings: &str) -> Result<()> {
    let left = if converts(settings) || disabled("CLONE") || !can_clone(wt) {
        trace("git checks out every file: cloning is off, or this filesystem or config does not allow it");
        None
    } else {
        clone_files(wt, head.len() / 2, donors, settings).unwrap_or_else(|error| {
            trace(&format!("cloning stopped, git writes the rest: {error:#}"));
            None
        })
    };
    ensure!(!interrupted(), "interrupted");
    let Some(left) = left else {
        git::git(wt, &["reset", "--quiet", "--hard", "--no-recurse-submodules"])?;
        trace("git reset --hard");
        return Ok(());
    };
    // `git reset` would read every tree of the commit again first.
    let out = git::run(wt, &["checkout-index", "--quiet", "--force", "--index", "-z", "--stdin"], &[], Some(&left))?;
    ensure!(out.ok(), "git checkout-index failed: {}", out.stderr.trim());
    trace("git checkout-index");
    Ok(())
}

/// Returns the paths that are left for `git checkout-index`, with NULs between them. None: `git reset` has to
/// write what the index has no stat data for.
fn clone_files(wt: &Path, id_len: usize, donors: &[PathBuf], settings: &str) -> Result<Option<String>> {
    git::git(wt, &["-c", "core.hooksPath=/dev/null", "-c", "core.splitIndex=false", "read-tree", "HEAD"])?;
    trace("git read-tree");
    let converted = std::thread::spawn({
        let wt = wt.to_path_buf();
        move || converted(&wt)
    });
    let index_file = git_dir(wt)?.join("index");
    let mut index = Index::read(&index_file, id_len)?;
    let Some((donor, theirs)) = nearest(&index, donors, id_len) else { return Ok(None) };
    let found = index.find_in(&theirs);
    let entries = &index.entries;
    let fit = parallel(entries.len(), |at| found[at].is_some() && is_plain(&donor.join(&entries[at].path), entries[at].mode));

    let (dirs, home) = directories(entries, &fit, donor)?;

    let mut jobs = vec![];
    for dir in dirs.iter().skip(1).filter(|dir| !dirs[dir.parent].whole) {
        if dir.whole {
            jobs.push(dir.path);
        } else {
            std::fs::create_dir(wt.join(dir.path))?;
        }
    }
    let whole_dirs = jobs.len();
    let single = |at: &usize| fit[*at] && entries[*at].mode != SYMLINK && !dirs[home[*at]].whole;
    jobs.extend((0..entries.len()).filter(single).map(|at| entries[at].path.as_path()));
    // Before the first clone: git prefers a .gitattributes on the disk, and the donor's may be edited.
    let converted = converted.join().expect("a worker panicked")?;
    trace("compared with the nearest checkout");

    let ids: String = (0..entries.len()).filter(|at| fit[*at]).flat_map(|at| [hex(&entries[at].id), "\n".into()]).collect();
    let sizes = std::thread::scope(|scope| {
        let sizes = scope.spawn(|| sizes(wt, &ids));
        parallel(jobs.len(), |at| {
            if !interrupted() {
                // A clone that failed is a file for git to write.
                let _ = clone(&donor.join(jobs[at]), &wt.join(jobs[at]));
            }
        });
        sizes.join().expect("a worker panicked")
    });
    ensure!(!interrupted(), "interrupted");
    let mut sizes = sizes.into_iter();
    let sizes: Vec<Option<u64>> = fit.iter().map(|fit| if *fit { sizes.next()? } else { None }).collect();
    trace("cloned");

    let dir_mode = new_dir_mode(wt)?;
    parallel(dirs.len(), |at| {
        let dir = wt.join(dirs[at].path);
        let Some(meta) = dir.symlink_metadata().ok().filter(|_| dirs[at].whole) else { return };
        if meta.nlink() != dirs[at].tracked + 2 {
            // Something appeared in the donor after the look at it above.
            let _ = std::fs::remove_dir_all(&dir);
        } else {
            let _ = with_mode(&dir, meta, dir_mode);
        }
    });
    // Other line endings change the size of a file, and so does LFS. Any other filter may keep it.
    let size_tells = !settings.lines().any(|line| line.starts_with("filter.") && !line.starts_with("filter.lfs."));
    let clones = parallel(entries.len(), |at| {
        let entry = &entries[at];
        let path = wt.join(&entry.path);
        let meta = path.symlink_metadata().ok().filter(|meta| fit[at] && meta.is_file() && !converted.contains(&entry.path))?;
        let mode = if entry.mode == PROGRAM { 0o777 } else { 0o666 };
        let meta = with_mode(&path, meta, mode & dir_mode).ok()?;
        // After the clone: a file that is still as git recorded it was so while it was cloned. With the size of the
        // blob it also has its bytes: git did not convert them when it wrote the file.
        let now = donor.join(&entry.path).symlink_metadata().ok()?;
        Some((meta, size_tells && sizes[at] == Some(now.len()) && theirs.vouches_for(found[at]?, &now)))
    });

    // The others are read. Their stat data is older than the hash: a write in between shows up as a change.
    let unsure = (0..entries.len()).filter(|at| matches!(clones[*at], Some((_, false))));
    let (unsure, paths): (Vec<usize>, Vec<&str>) = unsure.filter_map(|at| Some((at, for_hash_object(&entries[at].path)?))).unzip();
    let mut good: Vec<bool> = clones.iter().map(|clone| matches!(clone, Some((_, true)))).collect();
    for (at, id) in unsure.into_iter().zip(hashes(wt, &paths)) {
        good[at] = id == Some(hex(&entries[at].id));
    }
    trace(&format!(
        "{} of {} files from {}: {whole_dirs} directories and {} files cloned, {} read",
        good.iter().filter(|good| **good).count(),
        entries.len(),
        donor.display(),
        jobs.len() - whole_dirs,
        paths.len(),
    ));
    let left: Option<Vec<&str>> = (0..entries.len()).filter(|at| !good[*at]).map(|at| entries[at].path.to_str()).collect();
    // A `checkout-index` takes the attributes from the disk, which are wrong until it has written them. Git LFS
    // downloads its files one by one for it, and all at once for a `git reset`.
    let is_plain = |paths: &Vec<&str>| converted.is_empty() && !paths.iter().any(|path| path.ends_with(".gitattributes"));
    let left = left.filter(is_plain).map(|paths| paths.join("\0"));
    for at in (0..good.len()).filter(|at| good[*at]) {
        index.record(at, &clones[at].as_ref().unwrap().0);
    }
    index.save(&index_file)?;
    Ok(left)
}

/// The settings of `wt` that change how it is checked out, and its directory for hooks: a line for each.
pub fn settings(wt: &Path) -> Result<String> {
    let names = r"^(core\.(autocrlf|eol|sparsecheckout|hookspath)$|filter\.)";
    Ok(git::run(wt, &["config", "--type=bool-or-str", "--get-regexp", names], &[], None)?.stdout)
}

/// Whether the settings change line endings on checkout or leave files out of it.
pub fn converts(settings: &str) -> bool {
    // The last value of a key is the one that counts.
    let set: HashMap<&str, &str> = settings.lines().filter_map(|line| line.split_once(' ')).collect();
    let is = |key: &str, value: &str| set.get(key).is_some_and(|set| set.eq_ignore_ascii_case(value));
    is("core.autocrlf", "true") || is("core.eol", "crlf") || is("core.sparsecheckout", "true")
}

/// The files that an attribute makes git change on checkout. Git reads the attributes from the index of `wt`.
fn converted(wt: &Path) -> Result<HashSet<PathBuf>> {
    let as_stored = ":(exclude,attr:!filter !ident !working-tree-encoding !eol)";
    let with_lf = ":(exclude,attr:!filter !ident !working-tree-encoding eol=lf)";
    let out = git::git(wt, &["ls-files", "-z", "--", as_stored, with_lf])?;
    Ok(out.split_terminator('\0').map(PathBuf::from).collect())
}

/// The size of each blob in `ids`.
fn sizes(wt: &Path, ids: &str) -> Vec<Option<u64>> {
    let out = git::run(wt, &["cat-file", "--batch-check=%(objectsize)", "--buffer"], &[], Some(ids));
    out.map_or_else(|_| vec![], |out| out.stdout.lines().map(|size| size.parse().ok()).collect())
}

/// The donor with the most files that `index` wants, the first of equals, and its index.
pub fn nearest<'a>(index: &Index, donors: &'a [PathBuf], id_len: usize) -> Option<(&'a Path, Index)> {
    let read = |at: usize| Index::read(&git_dir(donors.get(at)?).ok()?.join("index"), id_len).ok();
    let missing = |at: usize| Some((index.find_in(&read(at)?).iter().filter(|found| found.is_none()).count(), at));
    let (_, best) = match missing(0) {
        // Most often the first has every file, and the others are not worth reading.
        Some((0, first)) => (0, first),
        _ => parallel(donors.len(), missing).into_iter().flatten().min()?,
    };
    Some((donors[best].as_path(), read(best)?))
}

/// The directories of the entries, and for each entry the place of its own in that list. Those with a tracked file
/// that does not `fit` below them, or with anything untracked, are not cloned as a whole.
fn directories<'a>(entries: &'a [Entry], fit: &[bool], donor: &Path) -> Result<(Vec<Dir<'a>>, Vec<usize>)> {
    let mut dirs = vec![];
    let mut known = HashMap::new();
    let mut home = vec![];
    for entry in entries {
        let dir = directory(entry.path.parent().context("an entry without a name")?, &mut dirs, &mut known);
        dirs[dir].tracked += 1;
        home.push(dir);
    }
    // Only APFS clones a directory in one call, and counts all entries of a directory in its links.
    let clones_dirs = cfg!(target_os = "macos") && !disabled("BULK");
    let whole = parallel(dirs.len(), |at| {
        let holds_only_tracked = |meta: Metadata| meta.is_dir() && flags(&meta) == 0 && meta.nlink() == dirs[at].tracked + 2;
        clones_dirs && at > 0 && donor.join(dirs[at].path).symlink_metadata().is_ok_and(holds_only_tracked)
    });
    for (dir, whole) in dirs.iter_mut().zip(whole) {
        dir.whole = whole;
    }
    for (at, _) in fit.iter().enumerate().filter(|(_, fit)| !**fit) {
        dirs[home[at]].whole = false;
    }
    for at in (1..dirs.len()).rev() {
        if !dirs[at].whole {
            let parent = dirs[at].parent;
            dirs[parent].whole = false;
        }
    }
    Ok((dirs, home))
}

/// The place of `path` in `dirs`. Adds it and the directories above it, which come first.
fn directory<'a>(path: &'a Path, dirs: &mut Vec<Dir<'a>>, known: &mut HashMap<&'a Path, usize>) -> usize {
    if let Some(&at) = known.get(path) {
        return at;
    }
    let mut parent = 0;
    if let Some(up) = path.parent() {
        parent = directory(up, dirs, known);
        dirs[parent].tracked += 1;
    }
    known.insert(path, dirs.len());
    dirs.push(Dir { path, parent, tracked: 0, whole: false });
    dirs.len() - 1
}

/// Whether the file on disk is of the kind that git means by `mode`.
fn is_plain(path: &Path, mode: u32) -> bool {
    path.symlink_metadata().is_ok_and(|meta| {
        let kind = match mode {
            FILE | PROGRAM => meta.is_file(),
            SYMLINK => meta.is_symlink(),
            _ => false,
        };
        kind && flags(&meta) == 0
    })
}

/// The path, if it is one that `git hash-object` reads as it is from a line.
fn for_hash_object(path: &Path) -> Option<&str> {
    path.to_str().filter(|name| !name.starts_with('"') && !name.contains(['\n', '\r']))
}

/// BSD flags. A clone keeps them, and a locked file could not be replaced or removed.
#[cfg(target_os = "macos")]
pub fn flags(meta: &Metadata) -> u32 {
    std::os::macos::fs::MetadataExt::st_flags(meta)
}

#[cfg(not(target_os = "macos"))]
pub fn flags(_: &Metadata) -> u32 {
    0
}

/// The `lstat` of `path` after giving it the mode git would create it with.
fn with_mode(path: &Path, meta: Metadata, mode: u32) -> std::io::Result<Metadata> {
    if meta.mode() & 0o7777 == mode {
        return Ok(meta);
    }
    std::fs::set_permissions(path, Permissions::from_mode(mode))?;
    path.symlink_metadata()
}

/// What the umask leaves of 777. Reading the umask itself would change it for all threads for a moment.
fn new_dir_mode(wt: &Path) -> std::io::Result<u32> {
    let probe = wt.join(".airfield-probe");
    std::fs::create_dir(&probe)?;
    let mode = probe.metadata()?.mode() & 0o777;
    std::fs::remove_dir(&probe)?;
    Ok(mode)
}

/// Copies a file, on APFS also a directory, by sharing its disk blocks until one side writes to them.
#[cfg(target_os = "macos")]
pub fn clone(from: &Path, to: &Path) -> std::io::Result<()> {
    Ok(rustix::fs::fclonefileat(File::open(from)?, rustix::fs::CWD, to, rustix::fs::CloneFlags::empty())?)
}

#[cfg(target_os = "linux")]
pub fn clone(from: &Path, to: &Path) -> std::io::Result<()> {
    let source = File::open(from)?;
    let meta = source.metadata()?;
    // With the mode of the source from the start: a private file is not open to others for a moment.
    let target = File::options().write(true).create_new(true).mode(meta.mode()).open(to)?;
    // The time as on APFS. An old one also spares git a second look at a file written together with the index.
    let cloned = rustix::fs::ioctl_ficlone(&target, &source).map_err(std::io::Error::from).and_then(|()| target.set_modified(meta.modified()?));
    if cloned.is_err() {
        std::fs::remove_file(to)?;
    }
    cloned
}

fn can_clone(wt: &Path) -> bool {
    let probe = wt.join(".airfield-probe");
    let cloned = clone(&wt.join(".git"), &probe).is_ok();
    let _ = std::fs::remove_file(&probe);
    cloned
}

/// The object id of each file's bytes, from several `git hash-object` at once. None: git could not read it.
fn hashes(wt: &Path, paths: &[&str]) -> Vec<Option<String>> {
    let jobs = threads().min(paths.len().div_ceil(100));
    let found = parallel(jobs, |job| {
        let input: String = paths.iter().skip(job).step_by(jobs).flat_map(|path| [*path, "\n"]).collect();
        git::run(wt, &["hash-object", "--no-filters", "--stdin-paths"], &[], Some(&input)).map_or_else(|_| String::new(), |out| out.stdout)
    });
    let mut ids = vec![None; paths.len()];
    for (job, lines) in found.iter().enumerate() {
        for (line, id) in lines.lines().enumerate() {
            ids[job + line * jobs] = Some(id.to_string());
        }
    }
    ids
}

fn hex(id: &[u8]) -> String {
    id.iter().flat_map(|byte| [byte >> 4, byte & 15]).map(|digit| char::from_digit(digit.into(), 16).unwrap()).collect()
}

/// The git directory of a worktree: `.git` itself, or what the file `.git` points to.
pub fn git_dir(wt: &Path) -> Result<PathBuf> {
    let dot_git = wt.join(".git");
    if dot_git.is_dir() {
        return Ok(dot_git);
    }
    let link = std::fs::read_to_string(&dot_git).with_context(|| format!("{} is not a worktree", wt.display()))?;
    Ok(wt.join(link.trim_end().strip_prefix("gitdir: ").context("a .git file without a gitdir")?))
}

/// Runs `work` for 0 to `count` on a few threads and returns the results in order.
pub fn parallel<R: Send>(count: usize, work: impl Fn(usize) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let worker = || {
        let mut done = vec![];
        loop {
            let at = next.fetch_add(1, Ordering::Relaxed);
            if at >= count {
                return done;
            }
            done.push((at, work(at)));
        }
    };
    let mut results: Vec<(usize, R)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads().min(count)).map(|_| scope.spawn(worker)).collect();
        workers.into_iter().flat_map(|thread| thread.join().expect("a worker panicked")).collect()
    });
    results.sort_by_key(|(at, _)| *at);
    results.into_iter().map(|(_, result)| result).collect()
}

fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |count| count.get().min(8))
}

/// `AIRFIELD_NO_CLONE`, `AIRFIELD_NO_BULK` (no whole directories) and `AIRFIELD_NO_POOL` (no spare).
pub fn disabled(what: &str) -> bool {
    std::env::var_os(format!("AIRFIELD_NO_{what}")).is_some()
}

/// With `AIRFIELD_TRACE`: what was done, and the time since the step before.
pub fn trace(message: &str) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    if std::env::var_os("AIRFIELD_TRACE").is_some() {
        let before = LAST.lock().unwrap().replace(Instant::now());
        eprintln!("airfield: {:>6} ms  {message}", before.map_or(0, |before| before.elapsed().as_millis()));
    }
}
