use anyhow::{ensure, Context, Result};
use std::ffi::OsString;
use std::fs::{File, Metadata};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Every entry starts with ctime, mtime, dev, inode, mode, uid, gid and size, then the object id.
const STAT_LEN: usize = 40;
const DEVICE: usize = 16;

/// The index file of a worktree: the files git tracks, and the stat data by which it sees a change.
pub struct Index {
    pub entries: Vec<Entry>,
    bytes: Vec<u8>,
    id_len: usize,
    /// When git wrote it, in seconds.
    written: u64,
}

pub struct Entry {
    pub path: PathBuf,
    pub mode: u32,
    pub id: Vec<u8>,
    at: usize,
}

impl Index {
    /// `id_len` is the length of an object id in bytes: 20, or 32 in a SHA-256 repository.
    pub fn read(file: &Path, id_len: usize) -> Result<Index> {
        let mut open = File::open(file).with_context(|| format!("no index at {}", file.display()))?;
        let written = open.metadata()?.modified()?.duration_since(UNIX_EPOCH)?.as_secs();
        let mut bytes = vec![];
        open.read_to_end(&mut bytes)?;
        let number = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        ensure!(bytes.len() >= 12 + id_len && bytes.starts_with(b"DIRC"), "{} is not an index", file.display());
        let version = number(4);
        ensure!((2..=4).contains(&version), "index version {version}");

        let mut entries = Vec::with_capacity(number(8) as usize);
        let mut path = vec![];
        let mut at = 12;
        for _ in 0..number(8) {
            let flags = at + STAT_LEN + id_len;
            let extended = bytes[flags] & 0x40 != 0;
            let mut next = flags + if extended { 4 } else { 2 };
            if version == 4 {
                let cut;
                (cut, next) = varint(&bytes, next);
                path.truncate(path.len() - cut);
            } else {
                path.clear();
            }
            let end = next + bytes[next..].iter().position(|byte| *byte == 0).context("an index entry without an end")?;
            path.extend_from_slice(&bytes[next..end]);
            entries.push(Entry {
                path: OsString::from_vec(path.clone()).into(),
                mode: number(at + 24),
                id: bytes[at + STAT_LEN..flags].to_vec(),
                at,
            });
            // Versions 2 and 3 pad an entry with 1 to 8 NULs to a multiple of 8 bytes.
            at = if version == 4 { end + 1 } else { at + ((end - at) / 8 + 1) * 8 };
        }
        // An extension in lowercase changes what the entries mean: a split or a sparse index.
        while at < bytes.len() - id_len {
            ensure!(!bytes[at].is_ascii_lowercase(), "a split or sparse index");
            at += 8 + number(at + 4) as usize;
        }
        Ok(Index { entries, bytes, id_len, written })
    }

    /// For every entry, where `other` has the same file at the same path. Git keeps both sorted by path.
    pub fn find_in(&self, other: &Index) -> Vec<Option<usize>> {
        let mut at = 0;
        let find = |entry: &Entry| {
            while other.entries.get(at).is_some_and(|theirs| theirs.path.as_os_str() < entry.path.as_os_str()) {
                at += 1;
            }
            let theirs = other.entries.get(at)?;
            (theirs.path == entry.path && theirs.id == entry.id && theirs.mode == entry.mode).then_some(at)
        };
        self.entries.iter().map(find).collect()
    }

    /// Whether git, by its own rule, takes a file with this `lstat` as unchanged without reading it.
    /// Not when the file and the index are from the same second: a later write may not show in the times.
    pub fn vouches_for(&self, entry: usize, meta: &Metadata) -> bool {
        let at = self.entries[entry].at;
        // Git leaves out the device too: its number can change with a restart.
        let same = |(offset, value): (usize, u32)| offset == DEVICE || self.bytes[at + offset..at + offset + 4] == value.to_be_bytes();
        (meta.mtime() as u64) < self.written && stat_fields(meta).into_iter().all(same)
    }

    /// Stores the `lstat` of an entry's file, so that git takes the file as checked out.
    pub fn record(&mut self, entry: usize, meta: &Metadata) {
        let at = self.entries[entry].at;
        for (offset, value) in stat_fields(meta) {
            self.bytes[at + offset..at + offset + 4].copy_from_slice(&value.to_be_bytes());
        }
    }

    /// Writes the index back through `index.lock`, as git does.
    pub fn save(mut self, file: &Path) -> Result<()> {
        // A zero checksum means "not computed". The git command that follows writes a real one.
        let end = self.bytes.len() - self.id_len;
        self.bytes[end..].fill(0);
        let lock = file.with_extension("lock");
        let mut out = File::create_new(&lock).with_context(|| format!("cannot lock {}", file.display()))?;
        let saved = out.write_all(&self.bytes).and_then(|()| std::fs::rename(&lock, file));
        if saved.is_err() {
            std::fs::remove_file(&lock)?;
        }
        Ok(saved?)
    }
}

/// The `lstat` of a file as an entry stores it: the offset in the entry and the value.
fn stat_fields(meta: &Metadata) -> [(usize, u32); 9] {
    [
        (0, meta.ctime() as u32),
        (4, meta.ctime_nsec() as u32),
        (8, meta.mtime() as u32),
        (12, meta.mtime_nsec() as u32),
        (DEVICE, meta.dev() as u32),
        (20, meta.ino() as u32),
        (28, meta.uid()),
        (32, meta.gid()),
        (36, meta.size() as u32),
    ]
}

/// Git's variable-length number at `at`, and the position after it.
fn varint(bytes: &[u8], mut at: usize) -> (usize, usize) {
    let mut value = (bytes[at] & 127) as usize;
    while bytes[at] & 128 != 0 {
        at += 1;
        value = ((value + 1) << 7) + (bytes[at] & 127) as usize;
    }
    (value, at + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git;

    /// Git writes the index in every version, and reads back what `record` changed.
    #[test]
    fn reads_and_patches_every_version_like_git_does() {
        let dir = std::env::temp_dir().join(format!("airfield-index-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("deep/er")).unwrap();
        git::git(&dir, &["init", "-q"]).unwrap();
        let long = "n".repeat(200);
        for name in ["a", "deep/er/file.txt", "deep/er/filf.txt", "deep/x", "seven77", "eight888", "ąść", &long] {
            std::fs::write(dir.join(name), name).unwrap();
        }
        git::git(&dir, &["add", "."]).unwrap();
        let file = dir.join(".git/index");

        for version in ["2", "3", "4"] {
            // Version 3 exists only for extended flags, which intent-to-add sets.
            if version == "3" {
                std::fs::write(dir.join("later"), "later").unwrap();
                git::git(&dir, &["add", "--intent-to-add", "later"]).unwrap();
            }
            git::git(&dir, &["update-index", "--index-version", version]).unwrap();
            let mut index = Index::read(&file, 20).unwrap();
            let listed = git::git(&dir, &["ls-files", "--stage", "-z"]).unwrap();
            let ours: String = index
                .entries
                .iter()
                .map(|entry| {
                    let id: String = entry.id.iter().map(|byte| format!("{byte:02x}")).collect();
                    format!("{:06o} {id} 0\t{}\0", entry.mode, entry.path.display())
                })
                .collect();
            assert_eq!(ours, listed, "version {version}");

            // A new inode and ctime: git would call the file changed until the record is updated.
            std::fs::copy(dir.join("deep/x"), dir.join("copy")).unwrap();
            std::fs::rename(dir.join("copy"), dir.join("deep/x")).unwrap();
            let changed = || git::git(&dir, &["diff-files", "--name-only"]).unwrap();
            assert!(changed().contains("deep/x"), "version {version}");
            let at = index.entries.iter().position(|entry| entry.path == Path::new("deep/x")).unwrap();
            index.record(at, &dir.join("deep/x").symlink_metadata().unwrap());
            index.save(&file).unwrap();
            assert!(!changed().contains("deep/x"), "version {version}");
        }

        git::git(&dir, &["update-index", "--split-index"]).unwrap();
        assert!(Index::read(&file, 20).is_err(), "a split index has its entries in another file");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
