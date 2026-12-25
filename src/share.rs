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

/// Fills `wt`, which `git worktree add --no-checkout` made, with clones of the files that the nearest of
/// `donors` has. Git writes what is left: every file that the index has no stat data for.
/// The files of `spare` are moved instead, and true says that this happened.
pub fn share(wt: &Path, head: &str, donors: &[PathBuf], spare: Option<&Path>) -> Result<bool> {
    if disabled("CLONE") || !can_clone(wt) || converts(wt)? {
        trace("git checks out every file: cloning is off, or this filesystem or config does not allow it");
        return Ok(false);
    }
    git::git(wt, &["-c", "core.hooksPath=/dev/null", "-c", "core.splitIndex=false", "read-tree", "HEAD"])?;
    let index_file = git_dir(wt)?.join("index");
    let mut index = Index::read(&index_file, head.len() / 2)?;
    let Some((donor, same)) = nearest(&index, donors, head.len() / 2) else { return Ok(false) };
    // Git writes an unchanged file in another form when its attributes changed: such a spare is only cloned from.
    let same_attributes = || git::run(donor, &["diff", "--quiet", "HEAD", head, "--", ":(glob)**/.gitattributes"], &[], None).is_ok_and(|out| out.ok());
    if Some(donor) == spare && same_attributes() {
        take(donor, wt)?;
        trace("moved the files of the spare");
        return Ok(true);
    }

    let converted = converted(wt)?;
    let entries = &index.entries;
    let fit = parallel(entries.len(), |at| {
        let entry = &entries[at];
        same[at] && !converted.contains(&entry.path) && is_plain(&donor.join(&entry.path), entry)
    });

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
    parallel(jobs.len(), |at| {
        if !interrupted() {
            // A clone that failed is a file for git to write.
            let _ = clone(&donor.join(jobs[at]), &wt.join(jobs[at]));
        }
    });
    ensure!(!interrupted(), "interrupted");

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
    let stats = parallel(entries.len(), |at| {
        let mode = if entries[at].mode == PROGRAM { 0o777 } else { 0o666 };
        let path = wt.join(&entries[at].path);
        let meta = path.symlink_metadata().ok().filter(|meta| fit[at] && meta.is_file())?;
        with_mode(&path, meta, mode & dir_mode).ok()
    });

    // The stat data is older than the hash: a write in between shows up as a change.
    let (cloned, paths): (Vec<usize>, Vec<&str>) = (0..entries.len())
        .filter(|at| stats[*at].is_some())
        .filter_map(|at| Some((at, entries[at].path.to_str()?)))
        .unzip();
    let ids = hashes(wt, &paths);
    let verified: Vec<usize> = cloned.into_iter().zip(ids).filter(|(at, id)| *id == Some(hex(&entries[*at].id))).map(|(at, _)| at).collect();
    let (count, total) = (verified.len(), entries.len());
    trace(&format!(
        "{count} of {total} files from {}: {whole_dirs} directories and {} files cloned",
        donor.display(),
        jobs.len() - whole_dirs,
    ));
    for at in verified {
        index.record(at, stats[at].as_ref().unwrap());
    }
    index.save(&index_file)?;
    Ok(false)
}

/// Whether the config changes line endings on checkout or leaves files out of it.
fn converts(wt: &Path) -> Result<bool> {
    let query = ["config", "--type=bool-or-str", "--get-regexp", r"^core\.(autocrlf|eol|sparsecheckout)$"];
    let out = git::run(wt, &query, &[], None)?.stdout.to_lowercase();
    // The last value of a key is the one that counts.
    let set: HashMap<&str, &str> = out.lines().filter_map(|line| line.split_once(' ')).collect();
    let is = |key: &str, value: &str| set.get(key) == Some(&value);
    Ok(is("core.autocrlf", "true") || is("core.eol", "crlf") || is("core.sparsecheckout", "true"))
}

/// The files that an attribute makes git change on checkout. Git reads the attributes from the index of `wt`.
fn converted(wt: &Path) -> Result<HashSet<PathBuf>> {
    let as_stored = ":(exclude,attr:!filter !ident !working-tree-encoding !eol)";
    let with_lf = ":(exclude,attr:!filter !ident !working-tree-encoding eol=lf)";
    let out = git::git(wt, &["ls-files", "-z", "--", as_stored, with_lf])?;
    Ok(out.split('\0').map(PathBuf::from).collect())
}

/// The donor with the most files that `index` wants, the first of equals, and for each entry whether it has it.
pub fn nearest<'a>(index: &Index, donors: &'a [PathBuf], id_len: usize) -> Option<(&'a Path, Vec<bool>)> {
    let found = parallel(donors.len(), |at| Some(index.shared_with(&Index::read(&git_dir(&donors[at]).ok()?.join("index"), id_len).ok()?)));
    let known = donors.iter().zip(found).filter_map(|(donor, same)| Some((donor.as_path(), same?)));
    known.min_by_key(|(_, same)| same.iter().filter(|same| !**same).count())
}

/// Moves the files of `from` into `wt`, then its index, which describes them. A rename keeps their stat data.
fn take(from: &Path, wt: &Path) -> Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        if entry.file_name() != ".git" {
            std::fs::rename(entry.path(), wt.join(entry.file_name()))?;
        }
    }
    std::fs::rename(git_dir(from)?.join("index"), git_dir(wt)?.join("index"))?;
    Ok(())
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

/// Whether the file on disk is of the kind the entry names, and a name that `git hash-object` can be given.
fn is_plain(path: &Path, entry: &Entry) -> bool {
    let named = entry.path.to_str().is_some_and(|name| !name.starts_with('"') && !name.contains(['\n', '\r']));
    named
        && path.symlink_metadata().is_ok_and(|meta| {
            let kind = match entry.mode {
                FILE | PROGRAM => meta.is_file(),
                SYMLINK => meta.is_symlink(),
                _ => false,
            };
            kind && flags(&meta) == 0
        })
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
pub fn hashes(wt: &Path, paths: &[&str]) -> Vec<Option<String>> {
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

pub fn hex(id: &[u8]) -> String {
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
