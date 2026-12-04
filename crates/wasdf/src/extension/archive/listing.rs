//! The `@/archive` mount: an archive's members as virtual directories.
//!
//! `@/archive/<the archive's absolute path>/<member path>` — the boundary is
//! the first component that is a real file. A listing comes from the
//! `archive-protocol` tool (`bsdtar -tv`), parsed once into a tree and cached.

use std::collections::BTreeMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::core::{Entry, OptionStore};
use crate::vfs::{vfs_root, VfsProvider};

pub const MOUNT: &str = "archive";
const PROTOCOL: &str = "archive.protocol";
const CACHE_SIZE: usize = 8;

/// Names `open_as_dir` takes for archives.
const SUFFIXES: &[&str] =
    &[".tar", ".tar.gz", ".tgz", ".tar.bz2", ".tbz", ".tar.xz", ".txz", ".zip", ".7z", ".rar"];

pub fn is_archive_name(name: &str) -> bool {
    let n = name.to_lowercase();
    SUFFIXES.iter().any(|s| n.ends_with(s))
}

/// `@/archive` for the archive at real `file`.
pub fn mount_path(file: &Path) -> PathBuf {
    let mut p = vfs_root().join(MOUNT);
    p.extend(file.components().filter(|c| matches!(c, Component::Normal(_))));
    p
}

/// Split a path under the mount into the archive's real path and the member
/// path inside it (`""` for its top). `None` when no component is a file.
pub fn split(path: &Path) -> Option<(PathBuf, String)> {
    let rel = path.strip_prefix(vfs_root().join(MOUNT)).ok()?;
    let mut real = PathBuf::from("/");
    let mut comps = rel.components();
    for c in comps.by_ref() {
        real.push(c);
        if real.is_file() {
            let member: Vec<String> = comps.map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
            return Some((real, member.join("/")));
        }
    }
    None
}

/// One member of an archive.
#[derive(Debug, Clone, PartialEq)]
pub struct Member {
    pub is_dir: bool,
    pub size: u64,
    pub mode: u32,
    pub owner: String,
    pub group: String,
    pub modified: Option<SystemTime>,
}

impl Member {
    fn implied_dir() -> Self {
        Member { is_dir: true, size: 0, mode: 0o040755, owner: String::new(), group: String::new(), modified: None }
    }
}

/// An archive's members by their path inside it (`docs/x.md`), every
/// directory included even when the archive lists only its files.
pub type Tree = BTreeMap<String, Member>;

/// Parse `bsdtar -tv` output (run with `LC_ALL=C`): ls-style lines
/// `perm links owner group size Mon day time|year name`. A symlink's
/// ` -> target` is dropped from its name.
pub fn parse(listing: &str, now: SystemTime) -> Tree {
    let mut tree = Tree::new();
    for line in listing.lines() {
        let Some((fields, name)) = split_fields(line, 8) else { continue };
        let perm = fields[0];
        let name = if perm.starts_with('l') { name.split(" -> ").next().unwrap_or(name) } else { name };
        let name = name.trim_start_matches("./").trim_end_matches('/');
        if name.is_empty() || name == "." {
            continue;
        }
        let is_dir = perm.starts_with('d');
        let member = Member {
            is_dir,
            size: fields[4].parse().unwrap_or(0),
            mode: mode_of(perm),
            owner: fields[2].to_string(),
            group: fields[3].to_string(),
            modified: time_of(fields[5], fields[6], fields[7], now),
        };
        let mut parent = name;
        while let Some((p, _)) = parent.rsplit_once('/') {
            tree.entry(p.to_string()).or_insert_with(Member::implied_dir);
            parent = p;
        }
        tree.insert(name.to_string(), member);
    }
    tree
}

/// The first `n` whitespace-separated fields of `line` and the rest after
/// the single space that ends the last one.
fn split_fields(line: &str, n: usize) -> Option<(Vec<&str>, &str)> {
    let mut fields = Vec::with_capacity(n);
    let mut rest = line;
    for _ in 0..n {
        rest = rest.trim_start();
        let end = rest.find(' ')?;
        fields.push(&rest[..end]);
        rest = &rest[end..];
    }
    Some((fields, rest.strip_prefix(' ')?))
}

fn mode_of(perm: &str) -> u32 {
    let kind = match perm.chars().next() {
        Some('d') => 0o040000,
        Some('l') => 0o120000,
        _ => 0o100000,
    };
    let bits = perm.chars().skip(1).take(9).fold(0, |acc, c| (acc << 1) | u32::from(c != '-'));
    kind | bits
}

/// `Dec 4 20:42` (this year, or last year if that is ahead of `now`) or
/// `Dec 4 2023`, in local time like `ls`.
fn time_of(month: &str, day: &str, clock: &str, now: SystemTime) -> Option<SystemTime> {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let m = MONTHS.iter().position(|x| *x == month)? as i32;
    let d: i32 = day.parse().ok()?;
    if let Some((h, min)) = clock.split_once(':') {
        let (h, min) = (h.parse().ok()?, min.parse().ok()?);
        let year = local_year(now)?;
        let t = local_time(year, m, d, h, min)?;
        if t > now + Duration::from_secs(86_400) { local_time(year - 1, m, d, h, min) } else { Some(t) }
    } else {
        local_time(clock.parse().ok()?, m, d, 0, 0)
    }
}

/// The local calendar year of `t`.
fn local_year(t: SystemTime) -> Option<i32> {
    let secs = t.duration_since(UNIX_EPOCH).ok()?.as_secs() as libc::time_t;
    // SAFETY: `tm` is a plain C struct that `localtime_r` fills; both
    // pointers are valid for the call.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return None;
    }
    Some(tm.tm_year + 1900)
}

/// The instant of a local date and time (`month0` counts from 0).
fn local_time(year: i32, month0: i32, day: i32, hour: i32, min: i32) -> Option<SystemTime> {
    // SAFETY: as above; `tm_isdst = -1` lets `mktime` decide daylight time.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = month0;
    tm.tm_mday = day;
    tm.tm_hour = hour;
    tm.tm_min = min;
    tm.tm_isdst = -1;
    let secs = unsafe { libc::mktime(&mut tm) };
    (secs >= 0).then(|| UNIX_EPOCH + Duration::from_secs(secs as u64))
}

/// The children of `prefix` (`""` = the top) in `tree`, as entries under
/// `base` (the archive's mount path).
pub fn children(tree: &Tree, prefix: &str, base: &Path) -> Vec<Entry> {
    tree.iter()
        .filter(|(name, _)| match name.rsplit_once('/') {
            Some((parent, _)) => parent == prefix,
            None => prefix.is_empty(),
        })
        .map(|(name, m)| {
            let leaf = name.rsplit('/').next().unwrap_or(name).to_string();
            let path = base.join(name);
            let mut e = if m.is_dir { Entry::virtual_dir(path, leaf) } else { Entry::virtual_leaf(path, leaf) };
            e.size = m.size;
            e.mode = m.mode;
            e.owner = m.owner.as_str().into();
            e.group = m.group.as_str().into();
            e.modified = m.modified;
            e
        })
        .collect()
}

/// Parsed trees of the archives opened this session, most recent first,
/// keyed by path and the file's (mtime, size) so a changed archive re-reads.
#[derive(Default)]
pub struct Cache {
    trees: Mutex<Vec<(PathBuf, Stamp, Arc<Tree>)>>,
}

/// An archive file's (mtime, size): a change means a re-read.
type Stamp = (Option<SystemTime>, u64);

impl Cache {
    fn get(&self, file: &Path, stamp: Stamp) -> Option<Arc<Tree>> {
        let mut trees = self.trees.lock().ok()?;
        let i = trees.iter().position(|(p, s, _)| p == file && *s == stamp)?;
        let hit = trees.remove(i);
        let tree = hit.2.clone();
        trees.insert(0, hit);
        Some(tree)
    }

    fn put(&self, file: PathBuf, stamp: Stamp, tree: Arc<Tree>) {
        if let Ok(mut trees) = self.trees.lock() {
            trees.retain(|(p, _, _)| *p != file);
            trees.insert(0, (file, stamp, tree));
            trees.truncate(CACHE_SIZE);
        }
    }

    /// The archives in the cache, most recent first.
    pub fn opened(&self) -> Vec<PathBuf> {
        self.trees.lock().map(|t| t.iter().map(|(p, _, _)| p.clone()).collect()).unwrap_or_default()
    }
}

pub struct ArchiveProvider {
    pub cache: Arc<Cache>,
    pub options: Arc<OnceLock<Arc<OptionStore>>>,
}

impl ArchiveProvider {
    fn tool(&self) -> String {
        self.options.get().map(|o| o.get_str(PROTOCOL)).filter(|t| !t.is_empty()).unwrap_or_else(|| "bsdtar".into())
    }

    fn tree(&self, file: &Path) -> io::Result<Arc<Tree>> {
        let meta = std::fs::metadata(file)?;
        let stamp = (meta.modified().ok(), meta.len());
        if let Some(tree) = self.cache.get(file, stamp) {
            return Ok(tree);
        }
        let tool = self.tool();
        let out = Command::new(&tool).arg("-tvf").arg(file).env("LC_ALL", "C").output().map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                io::Error::new(io::ErrorKind::NotFound, format!("archive-protocol: {tool} not available"))
            } else {
                io::Error::other(format!("archive-protocol: {tool}: {e}"))
            }
        })?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(io::Error::other(err.lines().next().unwrap_or("cannot list the archive").to_string()));
        }
        let tree = Arc::new(parse(&String::from_utf8_lossy(&out.stdout), SystemTime::now()));
        self.cache.put(file.to_path_buf(), stamp, tree.clone());
        Ok(tree)
    }
}

impl ArchiveProvider {
    /// A level above the opened archives (`@/archive/home/u`): the next
    /// component of each archive path under it, so the trail and `a` can
    /// walk it. Nothing is read from disk.
    fn above_archives(&self, path: &Path) -> io::Result<Vec<Entry>> {
        let mut entries: Vec<Entry> = Vec::new();
        for file in self.cache.opened() {
            let full = mount_path(&file);
            let Some(next) = full.strip_prefix(path).ok().and_then(|rest| rest.components().next()) else { continue };
            let child = path.join(next);
            if !entries.iter().any(|e| e.path == child) {
                entries.push(Entry::virtual_dir(child, next.as_os_str().to_string_lossy().into_owned()));
            }
        }
        if entries.is_empty() {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("no archive opened under {}", path.display())));
        }
        Ok(entries)
    }
}

impl VfsProvider for ArchiveProvider {
    fn mount(&self) -> &str {
        MOUNT
    }

    fn list(&self, path: &Path) -> io::Result<Vec<Entry>> {
        if path == vfs_root().join(MOUNT) {
            return Ok(self
                .cache
                .opened()
                .into_iter()
                .map(|f| {
                    let name = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    Entry::virtual_dir(mount_path(&f), name)
                })
                .collect());
        }
        let Some((file, member)) = split(path) else { return self.above_archives(path) };
        let tree = self.tree(&file)?;
        if !member.is_empty() && !tree.get(&member).is_some_and(|m| m.is_dir) {
            return Err(io::Error::new(io::ErrorKind::NotADirectory, format!("{member} is not a directory")));
        }
        Ok(children(&tree, &member, &mount_path(&file)))
    }

    fn open_as_dir(&self, file: &Path) -> Option<PathBuf> {
        let name = file.file_name()?.to_str()?;
        is_archive_name(name).then(|| mount_path(file))
    }

    fn at_root(&self) -> bool {
        false
    }

    fn up(&self, path: &Path) -> Option<(PathBuf, PathBuf)> {
        let (file, member) = split(path)?;
        member.is_empty().then(|| (file.parent().unwrap_or(Path::new("/")).to_path_buf(), file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTING: &str = "\
-rw-r--r--  0 501    0           2 Dec  4 20:42 with space/a b.txt
drwxr-xr-x  0 szk    wheel       0 Dec  4 20:42 docs/
-rw-r--r--  0 szk    wheel       3 Jan  2  2023 docs/sub/x.md
lrwxr-xr-x  0 szk    wheel       0 Dec  4 20:42 link -> docs/x.md
";

    fn now() -> SystemTime {
        local_time(2026, 11, 5, 12, 0).unwrap()
    }

    /// Unlisted parents are implied directories; names keep their spaces;
    /// a symlink loses its target; the dates follow ls's two forms.
    #[test]
    fn a_listing_parses_into_a_tree_with_every_directory() {
        let tree = parse(LISTING, now());
        let names: Vec<&str> = tree.keys().map(String::as_str).collect();
        assert_eq!(names, ["docs", "docs/sub", "docs/sub/x.md", "link", "with space", "with space/a b.txt"]);
        assert!(tree["docs/sub"].is_dir && tree["with space"].is_dir && !tree["link"].is_dir);
        assert_eq!(tree["docs/sub/x.md"].size, 3);
        assert_eq!(tree["docs/sub/x.md"].mode, 0o100644);
        assert_eq!(tree["docs/sub/x.md"].modified, local_time(2023, 0, 2, 0, 0));
        assert_eq!(tree["docs"].modified, local_time(2026, 11, 4, 20, 42));
    }

    #[test]
    fn children_are_one_level_under_the_prefix() {
        let tree = parse(LISTING, now());
        let base = mount_path(Path::new("/a/b.zip"));
        let top: Vec<String> = children(&tree, "", &base).into_iter().map(|e| e.name).collect();
        assert_eq!(top, ["docs", "link", "with space"]);
        let sub = children(&tree, "docs/sub", &base);
        assert_eq!(sub[0].path, PathBuf::from("@/archive/a/b.zip/docs/sub/x.md"));
    }

    /// The archive is the first real file on the path; its top leads back to
    /// the directory holding it, with the cursor on it.
    #[test]
    fn a_mount_path_splits_at_the_archive_and_its_top_leads_back() {
        let dir = std::env::temp_dir().join(format!("wasdf-archive-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.zip");
        std::fs::write(&file, b"").unwrap();
        let p = ArchiveProvider { cache: Arc::default(), options: Arc::default() };
        let top = p.open_as_dir(&file).unwrap();
        assert_eq!(split(&top.join("docs/x.md")), Some((file.clone(), "docs/x.md".into())));
        assert_eq!(p.up(&top), Some((dir.clone(), file.clone())));
        assert_eq!(p.up(&top.join("docs")), None);
        assert!(p.open_as_dir(&dir.join("a.txt")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
