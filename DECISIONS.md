# Decisions

Places where IMPLEMENTATION.md was silent, ambiguous, or could not be
satisfied literally, and what was chosen.

## Deviations

**Path collisions are an error, not a rename.** The spec renames every
claimant of a contested path with a `~hash` suffix. That rule cannot be
associative on its own: after `merge(A, B)` the renamed files no longer
claim the original path, so `merge(merge(A, B), C)` differs from
`merge(A, B, C)` whenever C also claims it. Making it associative needs an
inverse rule that recognises granite's own suffixes, which is more
machinery than the problem deserves. Instead, `merge --layout paths` refuses
when any path has more than one claimant and prints each claimant's shard
and path. Since a path is a location and not identity, the user resolves a
collision by renaming one claimant in its shard and rescanning that shard;
nothing about the collection changes. Merge is then trivially associative
and order-independent. `--layout hash` is unaffected. Exit code is 1, as
the inputs need fixing before the command can be carried out.

**`hash` layout keeps no `paths` index.** The spec asks for one mapping
hashes to their source paths. Nothing in granite read it, it was the one file
under `.granite/` that a scan could not rebuild, and it tied the output to a
layout. Callers that need provenance keep it themselves, for example by
saving the source shards' indexes.

**Names the filesystem aliases are a merge failure, not an "existing" hit.**
APFS folds Unicode normalisation and, by default, case. Writing `café`
(NFD) after `café` (NFC) finds the NFC file already there. Treating that as
"already present" would put a name in the output index that `readdir` never
returns, and `verify` would then report it missing. Merge therefore checks
that the parent directory listing contains the exact name bytes before
accepting an existing file, and otherwise reports the entry (exit 3) without
writing. Discovery at merge time is what the spec asks for; this just makes
the discovery loud and keeps the output index truthful.

**Folders are made one name at a time and never followed.** Creating a
file's folders in one call resolves whatever is on the way: `Photos/y` merged
into an output holding `photos/` lands in `photos/` while the index says
`Photos/`, and a symlink where a folder should be takes the file outside the
output. Merge checks each folder's exact name and type before using or
creating it, and reports the file (exit 3) rather than write through an alias
or a symlink.

**A source index cannot place files in the output's `.granite/`.** `scan`
never lists granite's own files, but an index is a text file and can name
anything. Such a record is reported (exit 3) and not written.

**One writer of an index at a time.** The spec says nothing about two
commands running at once. Unguarded, two merges into one directory each write
an index of their own files only, and the later one wins. `scan` and `merge`
hold an exclusive `flock` on `.granite/lock` while they work, and a second
one waits. A merge plans before it locks, so that a refused merge writes
nothing, and plans again if the output's index was replaced while it waited.

**Copy verification hashes the stream as it is written, not a re-read.** A
re-read immediately after writing is served from the page cache and proves
nothing about the medium, which is the storage layer's job by axiom 4. What
the hash does prove is that the source bytes matched the index, which is the
realistic failure (a stale index).

**Merged files get a plain `fsync`, with a device-cache flush every 1000
files or 5 seconds.** std's `sync_all` and `sync_data` both issue
`F_FULLFSYNC` on macOS, about 6 ms per call, which made a merge of 12,000
small files take 85 seconds; a plain `fsync` (via `rustix`, keeping the
crate free of `unsafe`) is 0.2 ms and still orders the data before the
rename. At each flush the folders that gained entries are fsynced too, and
the last flush comes before the output index is written, so the index never
lists a file whose rename could still be lost. The periodic `F_FULLFSYNC`
bounds what a power loss can take back to one batch of already-renamed files;
those show up on the re-run as "exists with different content" and must be
removed by hand. Linux has no separate cache-flush call, so there `fsync` is
the full operation.

**`--index-dir` is also accepted by `merge` and `verify`.** Otherwise a shard
scanned from read-only media could never be merged or verified. `--name`
applies only to `scan` and `verify`; merge uses the default name for each
source.

**`sort -c` applies to the record region.** The header cannot be in sorted
order (`producer` sorts after `hash`). The CLI test strips the header before
checking.

**The output directory may not contain a source either.** The spec forbids
merging into a directory inside a source; the reverse (a source inside the
output) is also refused, since the output's index would then describe files
the merge did not write.

## Ambiguities resolved

- **Empty directories count as skipped** and so make `scan` exit 2, the same
  as any other entry that is not in the index.
- **`verify` exit code**: 3 for any missing, unindexed or changed file; 2 if
  the only problem was unreadable files; symlinks and other non-regular
  entries are ignored by verify because the index never contains them.
- **`ratio`** in `plan` is `naive_bytes / deduplicated_bytes`, printed as a
  multiplier, `null`/`n/a` when there is nothing to divide.
- **Per-file gate subsumes the cross-input check.** Every reader refuses any
  `hash` or `path_encoding` other than the one value v0 defines, so two
  accepted inputs necessarily agree. The check exists in one place
  (`IndexHeader::check`) instead of two.
- **Same hash, different size across inputs** is a corrupt index (or a hash
  collision) and aborts `plan`/`merge` with exit 1.
- **Refusal messages** follow the spec's wording and add a line naming the
  offending file, since `plan` and `merge` take many inputs.
- **Foreign journal** (different producer) is discarded with a notice and a
  full scan follows, rather than an error the user must clear by hand. A
  torn final line is dropped; the journal is truncated to its last complete
  record before appending.
- **Paths in human and JSON output** are shown in `escaped-bytes-v1` form,
  lossily converted to UTF-8. This is display only; no path ever passes
  through a `String` on a data path.
- **Copies preserve mode bits and mtime** from the source. Neither is
  identity, but an archive of photos is friendlier with its dates intact.
- **Temp space**: `scan` and `merge` sort in the directory that receives the
  index. `plan` and `verify` sort in the system temp dir (`TMPDIR`) because
  their inputs may be read-only. Set `TMPDIR` if the default is small.
- **Hints and the resume set are held in memory** (a hash map keyed by path).
  The external sort keeps the index build out of RAM as required; the hint
  map is roughly 100 bytes per file, which is acceptable at ten million files.
- **Progress** for scan, merge and verify is drawn on stderr only when it is
  a terminal, so scripted output is unchanged.
- **A file that changes type between the walk and the hash** (regular file
  replaced by a symlink) is recorded in `skipped`.
- **YAML crate**: `yaml-rust2` (0.12, maintained under the saphyr project).
  `serde_yaml` is archived; `serde_yml` was avoided on maintenance grounds.
  Headers are hand-emitted as the spec requires and only parsed with the
  crate.
- **Rust edition 2024**, since the toolchain and the existing manifest
  already used it; the spec asked for 2021 or later.
- **`mtime_nanos`** in hints is signed to represent pre-1970 timestamps.

## Declined

**Incremental merge through a server.** The idea was to add files to a shard
without first staging them as a shard: a process holding the output's index
in memory, saying which files it lacks and taking them one at a time, reached
over ssh. A prototype against 9e74104 (the index in memory behind a lock,
merge rebuilt on it, a wire protocol and a `serve` command) passed every
existing test and wrote byte-identical indexes. It was measured in December
2026 and not adopted:

- **Nothing in use got faster.** Merging 20,000 files took 5.2 s either way.
  Adding one file to a shard of 50,000 records went from 0.15 s to 0.08 s.
- **It was not incremental across runs.** Every process still loaded and
  rewrote the whole index (3.1 s and 2.6 s at five million records). Only a
  process that stays open would get the per-file cost of about 1 ms, and no
  caller is one.
- **It held the output's index in RAM,** 225 bytes per record, against the
  spec's "do not assume the index fits in RAM".
- **It was a quarter more code:** 1,402 lines added and 336 removed on 4,501,
  with a wire format to keep compatible while the index format itself is
  still version 0, and a server that reads another machine's input.
- **Staging turned out to be cheap.** The cross-machine case in real use is a
  small daily `rsync` into a folder that the importer has to read anyway.

The work did find four defects in merge, all present since the first
implementation: aliased folders, symlinked folders, `.granite/` paths and
concurrent writers, each covered above. Fixing those was worth more than the
feature. Reopen this when a long-lived process needs to write many small
files into a large shard.
