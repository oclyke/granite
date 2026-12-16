//! `merge`: materialise the union of N shards (§7.3).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::error::{Error, IoContext, Result};
use crate::extsort::Sorter;
use crate::fsutil::{self, fsync_dir, write_atomic};
use crate::hash::{BUF_SIZE, copy_hashing, hash_file};
use crate::hex;
use crate::index::{IndexWriter, Record, line_into};
use crate::pathenc;
use crate::plan::{self, Input, Plan, PlanOptions};
use crate::shard::{GRANITE_DIR, Layout};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputLayout {
    Paths,
    Hash,
}

pub struct MergeOptions {
    pub layout: OutputLayout,
    pub allow_duplicates: bool,
    pub index_dir: Option<PathBuf>,
    /// Places every source path under this relative directory in the output.
    pub under: Option<Vec<u8>>,
    pub pairwise: Option<bool>,
    pub sort_budget: usize,
}

pub struct MergePlan {
    pub plan: Plan,
    roots: Vec<PathBuf>,
    inputs: Vec<Input>,
    /// The output's own index, when it has one. It is input 0: its files are
    /// already in place, and index 0 sorts it first among records with
    /// identical lines. Held open so that `execute` can tell whether it was
    /// replaced after this plan read it.
    target: Option<fs::File>,
}

impl MergePlan {
    /// Path collisions block the `paths` layout: a path is a location in the
    /// output, and one location holds one file. The user resolves them by
    /// renaming in a source shard and rescanning it. The `hash` layout has no
    /// path collisions.
    pub fn blocked_by_collisions(&self, layout: OutputLayout) -> bool {
        layout == OutputLayout::Paths && !self.plan.collisions.is_empty()
    }

    /// Content held at more than one path blocks the `paths` layout unless
    /// allowed, since it would be written once per path. The `hash` layout
    /// stores each content once.
    pub fn blocked_by_duplicates(&self, opts: &MergeOptions) -> bool {
        opts.layout == OutputLayout::Paths
            && !opts.allow_duplicates
            && self.plan.report.duplicates > 0
    }

    /// Calls `f` for every hash held at more than one output path, with each
    /// input and record claiming it in path order.
    pub fn for_each_duplicate<E: From<Error>>(
        &self,
        mut f: impl FnMut(&[u8; 32], &[(usize, Record)]) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        let mut emit = |g: &[(usize, Record)]| match g {
            [(_, first), .., (_, last)] if first.path != last.path => f(&first.hash, g),
            _ => Ok(()),
        };
        let mut stream = plan::MergeStream::open(&self.inputs)?;
        let mut group: Vec<(usize, Record)> = Vec::new();
        while let Some(item) = stream.next()? {
            if group.first().is_some_and(|(_, r)| r.hash != item.1.hash) {
                emit(&group)?;
                group.clear();
            }
            group.push(item);
        }
        emit(&group)
    }

    /// Where input `idx`'s file for an output path lives.
    pub fn source(&self, idx: usize, path: &[u8]) -> PathBuf {
        self.roots[idx].join(bytes_path(&path[self.inputs[idx].prefix.len()..]))
    }

    fn held(&self, idx: usize) -> bool {
        self.target.is_some() && idx == 0
    }

    /// Whether the output's index is still the file this plan read. Every
    /// writer replaces the index by rename, so the same file has the same
    /// contents.
    fn current(&self, index: &Path) -> bool {
        match (&self.target, fs::metadata(index)) {
            (Some(read), Ok(now)) => read
                .metadata()
                .is_ok_and(|then| (then.dev(), then.ino()) == (now.dev(), now.ino())),
            (None, Err(_)) => true,
            _ => false,
        }
    }

    fn refuse_blocked(&self, opts: &MergeOptions) -> Result<()> {
        if self.blocked_by_collisions(opts.layout) {
            return Err(Error::Usage(format!(
                "{} paths are claimed by more than one file; resolve them before merging",
                self.plan.collisions.count()
            )));
        }
        if self.blocked_by_duplicates(opts) {
            return Err(Error::Usage(format!(
                "{} files are held at more than one path; resolve them or allow duplicates before merging",
                self.plan.report.duplicates
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Failure {
    pub path: Vec<u8>,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct MergeReport {
    pub written: u64,
    pub existing: u64,
    pub bytes_written: u64,
    pub failed: Vec<Failure>,
    pub fingerprint: [u8; 32],
}

/// Canonicalises a path that may not exist yet by resolving its deepest
/// existing ancestor.
fn canonical_lenient(path: &Path) -> Result<PathBuf> {
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name().map(|n| n.to_owned()) else {
            return Err(Error::Usage(format!(
                "{} has no existing ancestor",
                path.display()
            )));
        };
        rest.push(name);
        if !existing.pop() || existing.as_os_str().is_empty() {
            existing = PathBuf::from(".");
        }
    }
    let mut out = fs::canonicalize(&existing).at(&existing)?;
    out.extend(rest.iter().rev());
    Ok(out)
}

pub fn prepare(roots: &[PathBuf], into: &Path, opts: &MergeOptions) -> Result<MergePlan> {
    if roots.is_empty() {
        return Err(Error::Usage("merge needs at least one source shard".into()));
    }
    let into_c = canonical_lenient(into)?;
    let prefix = match &opts.under {
        None => Vec::new(),
        Some(p) => {
            let mut p = p.as_slice();
            while let Some(rest) = p.strip_suffix(b"/") {
                p = rest;
            }
            pathenc::validate_relative(p)
                .map_err(|e| Error::Usage(format!("--under {}: {e}", pathenc::display(p))))?;
            [p, b"/"].concat()
        }
    };
    let out = Layout::in_shard(into);
    let target = if out.index.is_file() {
        Some(fs::File::open(&out.index).at(&out.index)?)
    } else {
        None
    };
    let mut all_roots = Vec::with_capacity(roots.len() + 1);
    let mut inputs = Vec::with_capacity(roots.len() + 1);
    if target.is_some() {
        all_roots.push(into.to_path_buf());
        inputs.push(Input {
            label: into.display().to_string(),
            index: out.index,
            prefix: Vec::new(),
        });
    }
    for root in roots {
        if !root.is_dir() {
            return Err(Error::Usage(format!(
                "{} is not a shard root directory",
                root.display()
            )));
        }
        let root_c = fs::canonicalize(root).at(root)?;
        if target.is_some() && root_c == into_c {
            continue;
        }
        if into_c.starts_with(&root_c) || root_c.starts_with(&into_c) {
            return Err(Error::Usage(format!(
                "output {} overlaps source shard {}",
                into.display(),
                root.display()
            )));
        }
        let layout = Layout::resolve(root, opts.index_dir.as_deref(), None).at(root)?;
        if !layout.index.is_file() {
            return Err(Error::Usage(format!(
                "{} has no index at {}\nhint:  run `granite scan` on it first",
                root.display(),
                layout.index.display()
            )));
        }
        all_roots.push(root.clone());
        inputs.push(Input {
            label: root.display().to_string(),
            index: layout.index,
            prefix: prefix.clone(),
        });
    }
    let plan = plan::plan(
        &inputs,
        &PlanOptions {
            pairwise: opts.pairwise,
            sort_budget: opts.sort_budget,
        },
    )?;

    Ok(MergePlan {
        plan,
        roots: all_roots,
        inputs,
        target,
    })
}

fn hash_layout_path(hash: &[u8; 32]) -> Vec<u8> {
    let hex = hex::encode(hash);
    format!("objects/{}/{hex}", &hex[..2]).into_bytes()
}

enum Outcome {
    Written(u64),
    Existing,
    Failed(String),
}

/// Directory listings cached for the alias check; cleared wholesale when full.
const DIR_CACHE_LIMIT: usize = 4096;

const ALIASED: &str = "the filesystem maps this name onto an existing entry spelled differently (case or Unicode normalisation); not written";

/// Flush cadence. Each file gets a plain fsync before its rename; this often,
/// the folders that gained entries are fsynced and the drive's own cache is
/// flushed, so a power loss can only take back a bounded number of renames.
const DEVICE_FLUSH_EVERY_FILES: u64 = 1000;
const DEVICE_FLUSH_EVERY: Duration = Duration::from_secs(5);

struct Writer<'a> {
    into: &'a Path,
    /// Copies are staged here, not beside their destination, so the output's
    /// folders only ever gain entries (and can be made append-only). It is
    /// inside the output, so the rename into place stays on one filesystem.
    tmp_dir: PathBuf,
    buf: Vec<u8>,
    dir_cache: HashMap<PathBuf, HashSet<Vec<u8>>>,
    /// Folders known to be real directories under their exact names, all the
    /// way up to the output. Cleared like `dir_cache`.
    sound: HashSet<PathBuf>,
    out_dir: fs::File,
    /// Folders that gained an entry or a subfolder since the last flush. The
    /// final flush precedes the index write, so the index never lists a file
    /// whose rename a power loss could take back; the next merge would trust it.
    dirty: HashSet<PathBuf>,
    since_flush: u64,
    last_flush: Instant,
}

impl Writer<'_> {
    fn flushed_write(&mut self) -> std::io::Result<()> {
        self.since_flush += 1;
        if self.since_flush >= DEVICE_FLUSH_EVERY_FILES
            || self.last_flush.elapsed() >= DEVICE_FLUSH_EVERY
        {
            self.flush_device()?;
        }
        Ok(())
    }

    fn flush_device(&mut self) -> std::io::Result<()> {
        for dir in self.dirty.drain() {
            fsutil::fsync(&fs::File::open(&dir)?)?;
        }
        fsutil::flush_device(&self.out_dir)?;
        self.since_flush = 0;
        self.last_flush = Instant::now();
        Ok(())
    }

    /// Whether `readdir` on `parent` returns exactly these name bytes. A lookup
    /// can succeed for a name the directory does not literally contain when the
    /// filesystem folds case or Unicode normalisation; such a name must not be
    /// indexed as if it had been written.
    fn listed(&mut self, parent: &Path, name: &[u8]) -> std::io::Result<bool> {
        use std::os::unix::ffi::OsStrExt;
        if !self.dir_cache.contains_key(parent) {
            if self.dir_cache.len() >= DIR_CACHE_LIMIT {
                self.dir_cache.clear();
            }
            let names = fs::read_dir(parent)?
                .map(|e| e.map(|e| e.file_name().as_bytes().to_vec()))
                .collect::<std::io::Result<HashSet<_>>>()?;
            self.dir_cache.insert(parent.to_path_buf(), names);
        }
        Ok(self.dir_cache[parent].contains(name))
    }

    fn note_entry(&mut self, parent: &Path, name: &[u8]) {
        if let Some(names) = self.dir_cache.get_mut(parent) {
            names.insert(name.to_vec());
        }
        self.dirty.insert(parent.to_path_buf());
    }

    /// Makes `dir` and its missing ancestors one name at a time, refusing a
    /// symlink or an aliased spelling anywhere on the way instead of following
    /// it: the file would land outside the output, or at a path other than the
    /// one the index records.
    fn make_dirs(&mut self, dir: &Path) -> std::io::Result<Option<&'static str>> {
        if dir == self.into || self.sound.contains(dir) {
            return Ok(None);
        }
        let parent = dir.parent().unwrap_or(self.into);
        if let Some(refusal) = self.make_dirs(parent)? {
            return Ok(Some(refusal));
        }
        let name = dir
            .file_name()
            .map(|n| n.as_encoded_bytes())
            .unwrap_or_default();
        match fs::symlink_metadata(dir) {
            Ok(meta) => {
                if !self.listed(parent, name)? {
                    return Ok(Some(ALIASED));
                }
                if !meta.is_dir() {
                    return Ok(Some(
                        "a folder on the way is a symlink or a file; not written",
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(dir)?;
                self.note_entry(parent, name);
            }
            Err(e) => return Err(e),
        }
        if self.sound.len() >= DIR_CACHE_LIMIT {
            self.sound.clear();
        }
        self.sound.insert(dir.to_path_buf());
        Ok(None)
    }

    fn place(&mut self, out_rel: &[u8], src: &Path, hash: &[u8; 32], size: u64) -> Outcome {
        // `scan` never indexes granite's own files, but nothing stops an index
        // from naming them.
        if out_rel.split(|&b| b == b'/').next() == Some(GRANITE_DIR.as_bytes()) {
            return Outcome::Failed("is among granite's own files; not written".into());
        }
        let out = self.into.join(bytes_path(out_rel));
        match self.place_inner(&out, src, hash, size) {
            Ok(o) => o,
            Err(e) => Outcome::Failed(e.to_string()),
        }
    }

    fn place_inner(
        &mut self,
        out: &Path,
        src: &Path,
        hash: &[u8; 32],
        size: u64,
    ) -> std::io::Result<Outcome> {
        let parent = out.parent().unwrap_or(self.into);
        let name = out
            .file_name()
            .map(|n| n.as_encoded_bytes())
            .unwrap_or_default();
        if let Some(refusal) = self.make_dirs(parent)? {
            return Ok(Outcome::Failed(refusal.into()));
        }
        if let Ok(meta) = fs::symlink_metadata(out) {
            if !self.listed(parent, name)? {
                return Ok(Outcome::Failed(ALIASED.into()));
            }
            if !meta.is_file() {
                return Ok(Outcome::Failed("exists and is not a regular file".into()));
            }
            if meta.len() == size && hash_file(out, &mut self.buf)?.0 == *hash {
                return Ok(Outcome::Existing);
            }
            return Ok(Outcome::Failed(
                "exists with different content; not overwritten".into(),
            ));
        }

        let src_meta = fs::metadata(src)?;
        let tmp = tempfile::NamedTempFile::new_in(&self.tmp_dir)?;
        let (got, n) = {
            let mut w = std::io::BufWriter::with_capacity(BUF_SIZE, tmp.as_file());
            let r = copy_hashing(src, &mut w, &mut self.buf)?;
            w.flush()?;
            r
        };
        if got != *hash {
            let (_, kept) = tmp.keep().map_err(|e| e.error)?;
            return Ok(Outcome::Failed(format!(
                "{} hashed to {} but the index says {}; partial copy left at {}",
                src.display(),
                hex::encode(&got),
                hex::encode(hash),
                kept.display()
            )));
        }
        let file = tmp.as_file();
        file.set_permissions(fs::Permissions::from_mode(src_meta.mode() & 0o777))?;
        if let Ok(mtime) = src_meta.modified() {
            file.set_modified(mtime)?;
        }
        fsutil::fsync(file)?;
        tmp.persist(out).map_err(|e| e.error)?;
        self.note_entry(parent, name);
        self.flushed_write()?;
        Ok(Outcome::Written(n))
    }
}

fn bytes_path(b: &[u8]) -> &Path {
    use std::os::unix::ffi::OsStrExt;
    Path::new(std::ffi::OsStr::from_bytes(b))
}

pub fn execute(
    mp: &MergePlan,
    into: &Path,
    opts: &MergeOptions,
    progress: &mut dyn FnMut(u64),
) -> Result<MergeReport> {
    mp.refuse_blocked(opts)?;
    let out_layout = Layout::in_shard(into);
    fs::create_dir_all(&out_layout.dir).at(&out_layout.dir)?;
    let _lock = fsutil::lock(&out_layout.lock).at(&out_layout.lock)?;
    // The plan was made before the lock was held. If a merge or scan this one
    // waited for has replaced the output's index since, plan again.
    let replanned;
    let mp = if mp.current(&out_layout.index) {
        mp
    } else {
        let sources = &mp.roots[usize::from(mp.target.is_some())..];
        replanned = prepare(sources, into, opts)?;
        replanned.refuse_blocked(opts)?;
        &replanned
    };
    let mut out_index = Sorter::new(&out_layout.dir, opts.sort_budget).at(&out_layout.dir)?;
    let tmp_dir = out_layout.dir.join("tmp");
    fs::create_dir_all(&tmp_dir).at(&tmp_dir)?;

    let mut report = MergeReport::default();
    let mut writer = Writer {
        into,
        tmp_dir,
        buf: vec![0u8; BUF_SIZE],
        dir_cache: HashMap::new(),
        sound: HashSet::new(),
        out_dir: fs::File::open(into).at(into)?,
        dirty: HashSet::new(),
        since_flush: 0,
        last_flush: Instant::now(),
    };

    // One hash's records, buffered so a copy already held by the output is
    // known before any path of that hash is placed.
    let mut place_group = |group: &[(usize, Record)]| -> Result<()> {
        let Some((_, head)) = group.first() else {
            return Ok(());
        };
        // The output's own files keep the paths they are at, whatever the layout,
        // so the index stays true when the output was built with another layout.
        let hash_path = hash_layout_path(&head.hash);
        let mut hash_placed = group
            .iter()
            .any(|(i, r)| mp.held(*i) && r.path == hash_path);
        let mut last_path: Option<&[u8]> = None;
        for (i, rec) in group {
            if last_path == Some(&rec.path[..]) {
                continue;
            }
            last_path = Some(&rec.path);
            let mine = mp.held(*i);
            let out_rel = match opts.layout {
                _ if mine => rec.path.clone(),
                OutputLayout::Paths => rec.path.clone(),
                OutputLayout::Hash if hash_placed => continue,
                OutputLayout::Hash => {
                    hash_placed = true;
                    hash_path.clone()
                }
            };
            progress(head.size);
            let outcome = if mine {
                Outcome::Existing
            } else {
                writer.place(&out_rel, &mp.source(*i, &rec.path), &head.hash, head.size)
            };
            match outcome {
                Outcome::Failed(reason) => {
                    report.failed.push(Failure {
                        path: out_rel,
                        reason,
                    });
                    continue;
                }
                Outcome::Written(n) => {
                    report.written += 1;
                    report.bytes_written += n;
                }
                Outcome::Existing => report.existing += 1,
            }
            let mut line = Vec::new();
            line_into(&head.hash, head.size, &out_rel, &mut line);
            out_index.push(line).at(&out_layout.dir)?;
        }
        Ok(())
    };

    let mut stream = plan::MergeStream::open(&mp.inputs)?;
    let mut group: Vec<(usize, Record)> = Vec::new();
    while let Some(item) = stream.next()? {
        if group.first().is_some_and(|(_, r)| r.hash != item.1.hash) {
            place_group(&group)?;
            group.clear();
        }
        group.push(item);
    }
    place_group(&group)?;

    writer.flush_device().at(into)?;

    let sorted = out_index.finish().at(&out_layout.dir)?;
    report.fingerprint = write_atomic(&out_layout.index, |w| {
        let mut iw = IndexWriter::new(w)?;
        for line in sorted {
            iw.write_line(&line?)?;
        }
        iw.finish()
    })
    .at(&out_layout.index)?;
    fsync_dir(into).at(into)?;
    Ok(report)
}
