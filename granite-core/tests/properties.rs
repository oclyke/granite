use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use granite_core::DEFAULT_SORT_BUDGET;
use granite_core::index::IndexReader;
use granite_core::merge::{self, MergeOptions, MergeReport, OutputLayout};
use granite_core::pathenc;
use granite_core::plan::{self, Input, PlanOptions};
use granite_core::scan::{self, ScanOptions};
use granite_core::verify::{self, VerifyOptions};
use proptest::prelude::*;

fn bytes_path(b: &[u8]) -> &Path {
    Path::new(std::ffi::OsStr::from_bytes(b))
}

/// Creates files; names the filesystem rejects (invalid UTF-8 on APFS) are skipped.
fn tree(root: &Path, files: &[(&[u8], &[u8])]) {
    fs::create_dir_all(root).unwrap();
    for (path, content) in files {
        let p = root.join(bytes_path(path));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let _ = fs::write(&p, content);
    }
}

fn scan_opts(force: bool) -> ScanOptions {
    ScanOptions {
        index_dir: None,
        name: None,
        force,
        jobs: 2,
        sort_budget: DEFAULT_SORT_BUDGET,
    }
}

fn do_scan(root: &Path, force: bool) -> Vec<u8> {
    scan::scan(root, &scan_opts(force), &mut |_| {}, &mut |_| {}).unwrap();
    fs::read(root.join(".granite/index")).unwrap()
}

fn merge_opts() -> MergeOptions {
    MergeOptions {
        layout: OutputLayout::Paths,
        allow_duplicates: true,
        index_dir: None,
        under: None,
        pairwise: None,
        sort_budget: DEFAULT_SORT_BUDGET,
    }
}

fn do_merge(roots: &[PathBuf], into: &Path) -> MergeReport {
    merge_with(roots, into, &merge_opts())
}

/// The only tolerated failure is the NFC/NFD pair on a normalisation-folding
/// filesystem (APFS), where the second spelling cannot be materialised.
fn merge_with(roots: &[PathBuf], into: &Path, opts: &MergeOptions) -> MergeReport {
    let mp = merge::prepare(roots, into, opts).unwrap();
    let r = merge::execute(&mp, into, opts, &mut |_| {}).unwrap();
    for f in &r.failed {
        assert!(f.reason.contains("normalisation"), "{f:?}");
    }
    r
}

fn do_verify(root: &Path) -> verify::VerifyReport {
    let opts = VerifyOptions {
        jobs: 2,
        index_dir: None,
        name: None,
        sort_budget: DEFAULT_SORT_BUDGET,
    };
    verify::verify(root, &opts, &mut |_| {}).unwrap()
}

fn read_tree(root: &Path) -> BTreeMap<Vec<u8>, Vec<u8>> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .map(Result::unwrap)
        .filter(|e| e.file_type().is_file())
        .map(|e| {
            let rel = e
                .path()
                .strip_prefix(root)
                .unwrap()
                .as_os_str()
                .as_bytes()
                .to_vec();
            (rel, fs::read(e.path()).unwrap())
        })
        .collect()
}

/// The tree and its index, minus `skip`. A filesystem that folds Unicode
/// normalisation (APFS) holds only one spelling of an NFC/NFD pair, and which
/// one depends on the order the shards arrive in.
fn tree_without(
    root: &Path,
    skip: &HashSet<Vec<u8>>,
) -> (BTreeMap<Vec<u8>, Vec<u8>>, Vec<granite_core::index::Record>) {
    let mut tree = read_tree(root);
    tree.retain(|p, _| !skip.contains(p) && p != b".granite/index");
    let mut recs = records(&root.join(".granite/index"));
    recs.retain(|r| !skip.contains(&r.path));
    (tree, recs)
}

fn records(index: &Path) -> Vec<granite_core::index::Record> {
    IndexReader::open(index)
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

struct Fixture {
    _dir: tempfile::TempDir,
    shards: Vec<PathBuf>,
    base: PathBuf,
}

/// Three overlapping shards covering every fixture case from §8.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let a = base.join("a");
    let b = base.join("b");
    let c = base.join("c");
    tree(
        &a,
        &[
            (b"photos/2019/IMG_001.jpg", b"jpeg-one"),
            (b"sorted/one.jpg", b"jpeg-one"),
            (b"dup/again/one.jpg", b"jpeg-one"),
            (b"notes.txt", b"notes version A"),
            (b"zero/a", b""),
            (b"zero/b", b""),
            (b"odd/new\nline\ttab.txt", b"odd name"),
            (b"odd/back\\slash", b"backslash"),
            (b"odd/bad\xff\xfe.bin", b"invalid utf8"),
            (b"unicode/caf\xc3\xa9.txt", b"accent"),
            (
                b"deep/a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s/t/leaf",
                b"deep",
            ),
        ],
    );
    tree(
        &b,
        &[
            (b"photos/2019/IMG_001.jpg", b"jpeg-one"),
            (b"notes-b.txt", b"notes version B"),
            (b"zero/c", b""),
            (b"unicode/cafe\xcc\x81.txt", b"accent"),
            (b"only-b.bin", b"exclusive to b"),
        ],
    );
    tree(
        &c,
        &[
            (b"unrelated/x", b"no overlap at all"),
            (b"unrelated/y", b"none"),
            (b"notes.txt", b"notes version A"),
        ],
    );
    tree(&base.join("empty"), &[]);
    for s in [&a, &b, &c] {
        do_scan(s, true);
    }
    do_scan(&base.join("empty"), true);
    Fixture {
        _dir: dir,
        shards: vec![a, b, c],
        base,
    }
}

#[test]
fn merge_is_order_independent() {
    let f = fixture();
    let perms = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let mut outputs = Vec::new();
    for (i, p) in perms.iter().enumerate() {
        let roots: Vec<PathBuf> = p.iter().map(|&k| f.shards[k].clone()).collect();
        let out = f.base.join(format!("out{i}"));
        do_merge(&roots, &out);
        outputs.push(read_tree(&out));
    }
    for o in &outputs[1..] {
        assert_eq!(o, &outputs[0]);
    }
    assert_eq!(
        outputs[0].get(&b"notes.txt"[..]).map(Vec::as_slice),
        Some(&b"notes version A"[..])
    );
}

#[test]
fn merge_is_associative() {
    let f = fixture();
    let ab = f.base.join("ab");
    do_merge(&f.shards[..2], &ab);
    let abc_nested = f.base.join("abc_nested");
    do_merge(&[ab.clone(), f.shards[2].clone()], &abc_nested);
    let abc_flat = f.base.join("abc_flat");
    do_merge(&f.shards, &abc_flat);
    assert_eq!(read_tree(&abc_nested), read_tree(&abc_flat));
}

#[test]
fn merge_is_idempotent() {
    let f = fixture();
    let out = f.base.join("out");
    let first = do_merge(&f.shards, &out);
    assert!(first.written > 0);
    let before = read_tree(&out);
    let again = do_merge(&f.shards, &out);
    assert_eq!(again.written, 0);
    assert_eq!(again.existing, first.written);
    assert_eq!(read_tree(&out), before);

    let mut roots = f.shards.clone();
    roots.push(out.clone());
    let out2 = f.base.join("out2");
    do_merge(&roots, &out2);
    assert_eq!(read_tree(&out2), read_tree(&out));
}

#[test]
fn index_is_deterministic() {
    let f = fixture();
    let a = &f.shards[0];
    let first = fs::read(a.join(".granite/index")).unwrap();
    assert_eq!(do_scan(a, true), first);

    let copy = f.base.join("elsewhere/deeper/a-copy");
    for (p, content) in read_tree(a) {
        if p.starts_with(b".granite/") {
            continue;
        }
        let dst = copy.join(bytes_path(&p));
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(dst, content).unwrap();
    }
    assert_eq!(do_scan(&copy, true), first);
    assert_eq!(
        granite_core::index::fingerprint(&copy.join(".granite/index")).unwrap(),
        granite_core::index::fingerprint(&a.join(".granite/index")).unwrap()
    );
}

#[test]
fn hints_are_inert() {
    let f = fixture();
    let a = &f.shards[0];
    let forced = do_scan(a, true);
    assert!(a.join(".granite/hints").exists());
    assert_eq!(do_scan(a, false), forced);
    fs::write(a.join("notes.txt"), b"changed after hints").unwrap();
    let hinted = do_scan(a, false);
    assert_ne!(hinted, forced);
    assert_eq!(do_scan(a, true), hinted);
}

#[test]
fn plan_matches_merge() {
    let f = fixture();
    let mut targets = f.shards.clone();
    targets.push(f.base.join("empty"));
    let inputs: Vec<Input> = targets
        .iter()
        .map(|t| Input {
            label: String::new(),
            index: t.join(".granite/index"),
            prefix: Vec::new(),
        })
        .collect();
    let p = plan::plan(
        &inputs,
        &PlanOptions {
            pairwise: None,
            sort_budget: DEFAULT_SORT_BUDGET,
        },
    )
    .unwrap();
    let out = f.base.join("out");
    let r = do_merge(&targets, &out);
    let recs = records(&out.join(".granite/index"));
    assert_eq!(
        p.report.union.materialised_paths,
        r.written + r.failed.len() as u64
    );
    assert_eq!(recs.len() as u64, r.written);
    let distinct: BTreeMap<[u8; 32], u64> = recs.iter().map(|r| (r.hash, r.size)).collect();
    assert_eq!(p.report.union.distinct_hashes, distinct.len() as u64);
    assert_eq!(
        p.report.union.deduplicated_bytes,
        distinct.values().sum::<u64>()
    );
    assert_eq!(p.report.collisions.count, 0);
    assert_eq!(p.report.shards[3].files, 0);
    let verified = do_verify(&out);
    assert!(verified.is_clean(), "{verified:?}");
}

#[test]
fn interrupted_scan_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("shard");
    let files: Vec<(Vec<u8>, Vec<u8>)> = (0..40)
        .map(|i| {
            (
                format!("d{}/f{i}", i % 3).into_bytes(),
                format!("content {i}").into_bytes(),
            )
        })
        .collect();
    let refs: Vec<(&[u8], &[u8])> = files
        .iter()
        .map(|(p, c)| (p.as_slice(), c.as_slice()))
        .collect();
    tree(&root, &refs);
    let full = do_scan(&root, true);
    let recs = records(&root.join(".granite/index"));
    fs::remove_dir_all(root.join(".granite")).unwrap();

    // Half the records journaled, then a torn write at the crash point.
    let mut journal = format!(
        "---\ngranite_journal_version: 0\nproducer: {}\n---\n",
        granite_core::index::PRODUCER
    )
    .into_bytes();
    for r in &recs[..20] {
        journal.extend_from_slice(format!("{}\t{}\t0\t", r.hex(), r.size).as_bytes());
        journal.extend_from_slice(&pathenc::encode(&r.path));
        journal.push(b'\n');
    }
    journal.extend_from_slice(b"0123456789abcdef\t12\t0\ttorn");
    fs::create_dir_all(root.join(".granite")).unwrap();
    fs::write(root.join(".granite/scan.journal"), &journal).unwrap();
    // Journaled files are trusted, not re-read: changing one must not show in the index.
    fs::write(
        root.join(bytes_path(&recs[0].path)),
        b"modified after journal",
    )
    .unwrap();

    let mut notes = Vec::new();
    scan::scan(
        &root,
        &scan_opts(true),
        &mut |m| notes.push(m.to_owned()),
        &mut |_| {},
    )
    .unwrap();
    assert!(notes.iter().any(|n| n.contains("resuming")), "{notes:?}");
    assert_eq!(fs::read(root.join(".granite/index")).unwrap(), full);
    assert!(!root.join(".granite/scan.journal").exists());
}

#[test]
fn collisions_block_paths_layout_with_locations() {
    let f = fixture();
    let d = f.base.join("d");
    tree(
        &d,
        &[
            (b"notes.txt", b"notes version D"),
            (b"only-b.bin", b"exclusive to b"),
        ],
    );
    do_scan(&d, true);
    let roots = vec![f.shards[0].clone(), f.shards[2].clone(), d.clone()];
    let out = f.base.join("out");
    let opts = merge_opts();
    let mp = merge::prepare(&roots, &out, &opts).unwrap();
    let groups: Vec<(Vec<u8>, Vec<plan::Claim>)> = mp
        .plan
        .collisions
        .iter()
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(groups.len() as u64, mp.plan.collisions.count());
    let (_, claims) = groups.iter().find(|(p, _)| p == b"notes.txt").unwrap();
    let by_shards: Vec<&[usize]> = claims.iter().map(|c| c.shards.as_slice()).collect();
    assert!(
        by_shards.contains(&&[0, 1][..]) && by_shards.contains(&&[2][..]),
        "{claims:?}"
    );
    assert!(mp.blocked_by_collisions(OutputLayout::Paths));
    assert!(merge::execute(&mp, &out, &opts, &mut |_| {}).is_err());
    assert!(!out.exists());

    let hashed = MergeOptions {
        layout: OutputLayout::Hash,
        ..merge_opts()
    };
    let mp = merge::prepare(&roots, &out, &hashed).unwrap();
    assert!(!mp.blocked_by_collisions(OutputLayout::Hash));
    let r = merge::execute(&mp, &out, &hashed, &mut |_| {}).unwrap();
    assert!(r.failed.is_empty(), "{:?}", r.failed);
}

#[test]
fn duplicates_block_paths_layout_unless_allowed() {
    let f = fixture();
    let out = f.base.join("out");
    let refuse = MergeOptions {
        allow_duplicates: false,
        ..merge_opts()
    };
    let mp = merge::prepare(&f.shards, &out, &refuse).unwrap();
    // jpeg-one, the empty file, and the NFC/NFD pair; notes.txt shares one path.
    assert_eq!(mp.plan.report.duplicates, 3);
    let mut groups = Vec::new();
    mp.for_each_duplicate(|_, claims| -> granite_core::Result<()> {
        groups.push(
            claims
                .iter()
                .map(|(_, r)| r.path.clone())
                .collect::<Vec<_>>(),
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(groups.len(), 3);
    assert!(groups.contains(&vec![
        b"zero/a".to_vec(),
        b"zero/b".to_vec(),
        b"zero/c".to_vec()
    ]));
    assert!(mp.blocked_by_duplicates(&refuse));
    assert!(merge::execute(&mp, &out, &refuse, &mut |_| {}).is_err());
    assert!(!out.exists());

    let hashed = MergeOptions {
        layout: OutputLayout::Hash,
        ..refuse
    };
    assert!(
        !merge::prepare(&f.shards, &out, &hashed)
            .unwrap()
            .blocked_by_duplicates(&hashed)
    );
}

#[test]
fn hash_layout_has_no_collisions() {
    let f = fixture();
    let out = f.base.join("out");
    let opts = MergeOptions {
        layout: OutputLayout::Hash,
        ..merge_opts()
    };
    let mp = merge::prepare(&f.shards, &out, &opts).unwrap();
    let r = merge::execute(&mp, &out, &opts, &mut |_| {}).unwrap();
    assert!(r.failed.is_empty(), "{:?}", r.failed);
    assert_eq!(r.written, mp.plan.report.union.distinct_hashes);
    assert_eq!(
        records(&out.join(".granite/index")).len() as u64,
        mp.plan.report.union.distinct_hashes
    );
    let verified = do_verify(&out);
    assert!(verified.is_clean());
}

#[test]
fn stale_source_leaves_partial_copy_outside_the_tree() {
    let f = fixture();
    let out = f.base.join("out");
    let src = &f.shards[2];
    fs::write(src.join("unrelated/x"), b"changed after scan").unwrap();
    let opts = MergeOptions {
        layout: OutputLayout::Hash,
        ..merge_opts()
    };
    let mp = merge::prepare(std::slice::from_ref(src), &out, &opts).unwrap();
    let r = merge::execute(&mp, &out, &opts, &mut |_| {}).unwrap();
    assert_eq!(r.failed.len(), 1, "{:?}", r.failed);
    assert_eq!(fs::read_dir(out.join(".granite/tmp")).unwrap().count(), 1);
    assert!(do_verify(&out).is_clean());
}

#[test]
fn merge_writes_only_where_its_index_says() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a"), dir.path().join("b"));
    tree(&a, &[(b"photos/x", b"one")]);
    // On a case-folding filesystem `Photos` resolves to the folder `a` made.
    tree(
        &b,
        &[
            (b"Photos/y", b"two"),
            (b"link/escaped", b"three"),
            (b"own/x", b"four"),
        ],
    );
    do_scan(&a, true);
    do_scan(&b, true);
    let index = b.join(".granite/index");
    let forged = fs::read_to_string(&index)
        .unwrap()
        .replace("own/x", ".granite/x");
    fs::write(&index, forged).unwrap();
    fs::rename(b.join("own/x"), b.join(".granite/x")).unwrap();

    let (out, outside) = (dir.path().join("out"), dir.path().join("outside"));
    fs::create_dir_all(&out).unwrap();
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, out.join("link")).unwrap();
    let opts = merge_opts();
    let mp = merge::prepare(&[a, b], &out, &opts).unwrap();
    merge::execute(&mp, &out, &opts, &mut |_| {}).unwrap();

    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    assert!(!out.join(".granite/x").exists());
    assert!(do_verify(&out).is_clean());
}

#[test]
fn merges_into_one_output_at_once_are_both_indexed() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    let roots = ["a", "b"].map(|name| {
        let root = dir.path().join(name);
        for i in 0..300 {
            let file = format!("{name}/{i}");
            tree(&root, &[(file.as_bytes(), file.as_bytes())]);
        }
        do_scan(&root, true);
        root
    });
    std::thread::scope(|s| {
        for root in &roots {
            s.spawn(|| do_merge(std::slice::from_ref(root), &out));
        }
    });
    assert_eq!(records(&out.join(".granite/index")).len(), 600);
    assert!(do_verify(&out).is_clean());
}

#[test]
fn layouts_mix_in_one_output() {
    let f = fixture();
    let hash = MergeOptions {
        layout: OutputLayout::Hash,
        ..merge_opts()
    };
    for (first, second) in [(&merge_opts(), &hash), (&hash, &merge_opts())] {
        let out = f.base.join(format!("mix-{:?}", first.layout));
        merge_with(&f.shards[..1], &out, first);
        merge_with(&f.shards[1..], &out, second);
        let verified = do_verify(&out);
        assert!(verified.is_clean(), "{:?}", verified.missing);
    }
}

#[test]
fn merging_one_shard_at_a_time_matches_merging_all() {
    let f = fixture();
    for layout in [OutputLayout::Paths, OutputLayout::Hash] {
        let opts = MergeOptions {
            layout,
            ..merge_opts()
        };
        let mut failed = HashSet::new();
        let flat = f.base.join(format!("flat-{layout:?}"));
        failed.extend(
            merge_with(&f.shards, &flat, &opts)
                .failed
                .into_iter()
                .map(|f| f.path),
        );
        let steps = f.base.join(format!("steps-{layout:?}"));
        for s in &f.shards {
            failed.extend(
                merge_with(std::slice::from_ref(s), &steps, &opts)
                    .failed
                    .into_iter()
                    .map(|f| f.path),
            );
        }
        assert_eq!(tree_without(&steps, &failed), tree_without(&flat, &failed));
        assert!(do_verify(&steps).is_clean());
    }

    let d = f.base.join("d");
    tree(&d, &[(b"notes.txt", b"notes version D")]);
    do_scan(&d, true);
    let mp = merge::prepare(&[d], &f.base.join("steps-Paths"), &merge_opts()).unwrap();
    assert!(mp.blocked_by_collisions(OutputLayout::Paths));
}

#[test]
fn under_prefixes_sources_and_locates_claimants() {
    let f = fixture();
    let out = f.base.join("out");
    let under = |p: &str| MergeOptions {
        under: Some(p.as_bytes().to_vec()),
        ..merge_opts()
    };
    merge_with(&f.shards[..1], &out, &under("x/"));
    let d = f.base.join("d");
    tree(&d, &[(b"notes.txt", b"notes version D")]);
    do_scan(&d, true);

    let mp = merge::prepare(std::slice::from_ref(&d), &out, &under("x")).unwrap();
    let (path, claims) = mp.plan.collisions.iter().unwrap().next().unwrap().unwrap();
    assert_eq!(path, b"x/notes.txt");
    let locs: Vec<PathBuf> = claims
        .iter()
        .flat_map(|c| &c.shards)
        .map(|&i| mp.source(i, &path))
        .collect();
    assert!(locs.contains(&out.join("x/notes.txt")), "{locs:?}");
    assert!(locs.contains(&d.join("notes.txt")), "{locs:?}");

    merge_with(&[d], &out, &under("y"));
    assert_eq!(
        fs::read(out.join("y/notes.txt")).unwrap(),
        b"notes version D"
    );
    assert!(do_verify(&out).is_clean());
}

#[test]
fn path_encoding_fixtures() {
    let cases: &[&[u8]] = &[
        b"\\",
        b"\t",
        b"\n",
        b"\r",
        b"a\\t",
        b"\\\\n",
        b"\x00\x01\x08\x7f",
        b"\x80\xff\xfe",
        b"bad\xff\xfe.bin",
        "caf\u{e9}".as_bytes(),
        "cafe\u{301}".as_bytes(),
    ];
    for c in cases {
        assert_eq!(pathenc::decode(&pathenc::encode(c)).unwrap(), *c);
    }
    assert_ne!(
        pathenc::encode("caf\u{e9}".as_bytes()),
        pathenc::encode("cafe\u{301}".as_bytes())
    );
}

proptest! {
    #[test]
    fn path_encoding_round_trips(p in proptest::collection::vec(any::<u8>().prop_filter("no NUL or /", |&b| b != 0 && b != b'/'), 0..64)) {
        prop_assert_eq!(pathenc::decode(&pathenc::encode(&p)).unwrap(), p);
    }
}
