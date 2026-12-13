use std::fs;
use std::path::{Path, PathBuf};

use git2_core::fuzz_targets::{
    fuzz_cas_pack_and_recipe, fuzz_delegated_record, fuzz_git_objects_and_index,
    fuzz_git_pack_writer, fuzz_json_codec, fuzz_mutation_plan, fuzz_operation_decode,
    fuzz_patch_apply_and_mbox, fuzz_pending_record, fuzz_policy_parse, fuzz_rebase_todo_and_merge,
    fuzz_reftable, fuzz_shallow_and_filter_pktline, fuzz_sidecar_archive, fuzz_sparse_index,
    fuzz_view_decode, fuzz_view_v6_conflict,
};

struct XorShift64(u64);

impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            usize::try_from(self.next() % bound as u64).unwrap_or(0)
        }
    }
}

fn corpus_files(target: &str) -> Vec<Vec<u8>> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let corpus_dir: PathBuf = manifest_dir
        .join("../..")
        .join("fuzz")
        .join("corpus")
        .join(target);
    let mut entries: Vec<_> = fs::read_dir(&corpus_dir)
        .unwrap_or_else(|err| panic!("missing fuzz corpus dir {}: {err}", corpus_dir.display()))
        .map(|res| res.unwrap().path())
        .filter(|path| path.is_file())
        .collect();
    entries.sort();
    assert!(
        !entries.is_empty(),
        "empty fuzz corpus dir {}",
        corpus_dir.display()
    );
    entries
        .into_iter()
        .map(|path| fs::read(path).unwrap())
        .collect()
}

fn mutate_and_run(seeds: &[Vec<u8>], f: fn(&[u8])) {
    f(&[]);
    f(&[0]);
    f(&[0xff; 16]);
    f(&[b'['; 100]);
    f(&[b'{'; 100]);

    let mut rng = XorShift64(0x9e37_79b9_7f4a_7c15);
    for seed in seeds {
        f(seed);
        for cut in [0usize, 1, seed.len() / 2, seed.len().saturating_sub(1)] {
            f(&seed[..cut]);
        }
        let mut trailing = seed.clone();
        trailing.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd]);
        f(&trailing);

        for offset in [0usize, seed.len() / 3, seed.len().saturating_sub(1)] {
            if !seed.is_empty() {
                let mut flipped = seed.clone();
                let pos = offset.min(flipped.len() - 1);
                flipped[pos] ^= 1 << (rng.next_usize(8));
                f(&flipped);
            }
        }

        if seed.len() >= 8 {
            let mut amplified = seed.clone();
            let pos = rng.next_usize(amplified.len().saturating_sub(7));
            amplified[pos..pos + 8].fill(0xff);
            f(&amplified);
        }

        for _ in 0..32 {
            let mut mutated = seed.clone();
            if mutated.is_empty() {
                mutated.push((rng.next() & 0xff) as u8);
            } else {
                let ops = 1 + rng.next_usize(4);
                for _ in 0..ops {
                    let pos = rng.next_usize(mutated.len());
                    mutated[pos] ^= (rng.next() & 0xff) as u8;
                }
            }
            f(&mutated);
        }
    }
}

#[cfg(unix)]
fn collect_repo_record_files(dir: &Path, out: &mut Vec<Vec<u8>>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_repo_record_files(&path, out);
        } else if path.is_file() {
            out.push(fs::read(path).unwrap());
        }
    }
}

#[cfg(unix)]
struct RepoGoldenSamples {
    views: Vec<Vec<u8>>,
    operations: Vec<Vec<u8>>,
    policy: Vec<Vec<u8>>,
    pending: Vec<Vec<u8>>,
    plans: Vec<Vec<u8>>,
    delegated: Vec<Vec<u8>>,
    archives: Vec<Vec<u8>>,
    indexes: Vec<Vec<u8>>,
}

#[cfg(unix)]
fn build_repo_golden_samples() -> RepoGoldenSamples {
    use std::ffi::OsString;
    use std::process::Command;

    use git2_core::history::{self, MergeOptions};
    use git2_core::repository::{AdoptOptions, LocalRepository};
    use git2_core::sidecar;
    use git2_core::stage;
    use git2_core::transaction::{self, Failpoint, RecoveryRepository};

    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "fuzz test")
            .env("GIT_AUTHOR_EMAIL", "fuzz@example.invalid")
            .env("GIT_COMMITTER_NAME", "fuzz test")
            .env("GIT_COMMITTER_EMAIL", "fuzz@example.invalid")
            .output()
            .unwrap();
        assert!(out.status.success());
    };
    git(&["init", "--quiet", "-b", "main"]);
    git(&["config", "user.name", "Fuzz Test"]);
    git(&["config", "user.email", "fuzz@example.invalid"]);
    fs::write(dir.path().join("base.txt"), b"base\n").unwrap();
    git(&["add", "base.txt"]);
    git(&["commit", "--quiet", "-m", "initial"]);

    let local = LocalRepository::discover(dir.path()).unwrap();
    local.adopt(AdoptOptions::default()).unwrap();

    fs::write(dir.path().join("base.txt"), b"changed\n").unwrap();
    let _ = stage::apply_with_hook(
        &local,
        dir.path(),
        false,
        &[OsString::from("base.txt")],
        |fp| {
            if fp == Failpoint::AfterPrepare {
                Err(git2_core::Error::UnsupportedRepository("stop".to_owned()))
            } else {
                Ok(())
            }
        },
    );
    let sidecar_root = local.git_dir().join("git2");
    let pending = vec![fs::read(sidecar_root.join("pending/active")).unwrap()];
    let plans = vec![fs::read(sidecar_root.join("pending/plan")).unwrap()];
    let rec = RecoveryRepository::open(dir.path()).unwrap();
    transaction::recover(&rec).unwrap();

    let archive_path = dir.path().join("export.git2sidecar");
    sidecar::export(&rec, &archive_path).unwrap();
    let archives = vec![fs::read(&archive_path).unwrap()];

    git(&["checkout", "--quiet", "-b", "side"]);
    fs::write(dir.path().join("base.txt"), b"side\n").unwrap();
    git(&["commit", "--quiet", "-am", "side"]);
    git(&["checkout", "--quiet", "main"]);
    fs::write(dir.path().join("base.txt"), b"main\n").unwrap();
    git(&["commit", "--quiet", "-am", "main"]);
    let _ = history::merge(
        &local,
        &MergeOptions {
            commit: "side".to_owned(),
            ff_only: false,
            no_ff: false,
            message: None,
            quiet: true,
        },
    );
    let delegated = vec![fs::read(sidecar_root.join("pending/delegated")).unwrap()];
    transaction::rollback(&rec).unwrap();

    let mut views = Vec::new();
    collect_repo_record_files(&sidecar_root.join("views"), &mut views);
    let mut operations = Vec::new();
    collect_repo_record_files(&sidecar_root.join("operations"), &mut operations);
    let policy = vec![fs::read(sidecar_root.join("policy")).unwrap()];
    let indexes = vec![fs::read(local.git_dir().join("index")).unwrap()];

    RepoGoldenSamples {
        views,
        operations,
        policy,
        pending,
        plans,
        delegated,
        archives,
        indexes,
    }
}

#[test]
fn fuzz_smoke_all_codec_targets() {
    let mut views = corpus_files("fuzz_view_decode");
    let mut operations = corpus_files("fuzz_operation_decode");
    let mut policies = corpus_files("fuzz_policy_parse");
    let mut pendings = corpus_files("fuzz_pending_record");
    let mut delegateds = corpus_files("fuzz_delegated_record");
    let mut plans = corpus_files("fuzz_mutation_plan");
    let mut archives = corpus_files("fuzz_sidecar_archive");
    let mut git_objects = corpus_files("fuzz_git_objects_and_index");
    let json_seeds = corpus_files("fuzz_json_codec");
    let sparse_indexes = corpus_files("fuzz_sparse_index");
    let reftable_seeds = corpus_files("fuzz_reftable");
    let shallow_pktline_seeds = corpus_files("fuzz_shallow_and_filter_pktline");
    let mut cas_pack_seeds = corpus_files("fuzz_cas_pack_and_recipe");
    let git_pack_seeds = corpus_files("fuzz_git_pack_writer");
    let patch_mbox_seeds = corpus_files("fuzz_patch_apply_and_mbox");
    let mut v6_conflict_seeds = corpus_files("fuzz_view_v6_conflict");
    let rebase_todo_seeds = corpus_files("fuzz_rebase_todo_and_merge");

    git_objects
        .push(b"commit 10\x00tree 0000000000000000000000000000000000000000\n\nmsg\n".to_vec());

    #[cfg(unix)]
    {
        let golden = build_repo_golden_samples();
        views.extend(golden.views);
        operations.extend(golden.operations);
        policies.extend(golden.policy);
        pendings.extend(golden.pending);
        plans.extend(golden.plans);
        delegateds.extend(golden.delegated);
        archives.extend(golden.archives);
        git_objects.extend(golden.indexes);
    }

    mutate_and_run(&views, fuzz_view_decode);
    mutate_and_run(&operations, fuzz_operation_decode);
    mutate_and_run(&policies, fuzz_policy_parse);
    mutate_and_run(&pendings, fuzz_pending_record);
    mutate_and_run(&delegateds, fuzz_delegated_record);
    mutate_and_run(&plans, fuzz_mutation_plan);
    mutate_and_run(&archives, fuzz_sidecar_archive);
    mutate_and_run(&git_objects, fuzz_git_objects_and_index);
    mutate_and_run(&json_seeds, fuzz_json_codec);
    mutate_and_run(&sparse_indexes, fuzz_sparse_index);
    mutate_and_run(&reftable_seeds, fuzz_reftable);
    mutate_and_run(&shallow_pktline_seeds, fuzz_shallow_and_filter_pktline);
    {
        use git2_core::recovery::ContentId;
        use git2_core::recovery_pack_support::{ChunkRecipe, write_pack_at};
        let pack_dir = tempfile::tempdir().unwrap();
        let c1 = b"golden pack chunk one\n";
        let c2 = vec![b'A'; 4096];
        let pack_id = write_pack_at(pack_dir.path(), &[c1.as_slice(), c2.as_slice()])
            .unwrap()
            .unwrap();
        let hex = pack_id.to_hex();
        cas_pack_seeds.push(fs::read(pack_dir.path().join(format!("pack-{hex}.g2p"))).unwrap());
        cas_pack_seeds.push(fs::read(pack_dir.path().join(format!("pack-{hex}.g2i"))).unwrap());
        let recipe = ChunkRecipe {
            total_size: (c1.len() + c2.len()) as u64,
            chunks: vec![
                (ContentId::for_bytes(c1), u32::try_from(c1.len()).unwrap()),
                (ContentId::for_bytes(&c2), u32::try_from(c2.len()).unwrap()),
            ],
        };
        cas_pack_seeds.push(recipe.encode().unwrap());
    }
    mutate_and_run(&cas_pack_seeds, fuzz_cas_pack_and_recipe);
    mutate_and_run(&git_pack_seeds, fuzz_git_pack_writer);
    mutate_and_run(&patch_mbox_seeds, fuzz_patch_apply_and_mbox);
    {
        use bstr::BString;
        use git2_core::object::ObjectFormat;
        use git2_core::recovery::{ContentId, RefStorage, View};
        let v6 = View {
            object_format: ObjectFormat::Sha1,
            ref_storage: RefStorage::Files,
            head: BString::from("ref: refs/heads/main\n"),
            index: Some(ContentId::for_bytes(b"multi-stage-index")),
            refs: vec![(
                BString::from("refs/heads/main"),
                BString::from("1111111111111111111111111111111111111111"),
            )],
            files: Vec::new(),
            retained_objects: Vec::new(),
            shallow_oids: Vec::new(),
            conflict_pseudo: vec![
                (
                    BString::from("MERGE_HEAD"),
                    ContentId::for_bytes(b"2222222222222222222222222222222222222222\n"),
                ),
                (
                    BString::from("MERGE_MSG"),
                    ContentId::for_bytes(b"Merge branch 'side'\n"),
                ),
            ],
        };
        v6_conflict_seeds.push(v6.encode().unwrap());
    }
    mutate_and_run(&v6_conflict_seeds, fuzz_view_v6_conflict);
    mutate_and_run(&rebase_todo_seeds, fuzz_rebase_todo_and_merge);
}

#[test]
fn scheduled_fuzz_regressions() {
    // 2026-12-09 scheduled failure: huge RFC 2822 year overflow + non-ASCII/out-of-range tz.
    fuzz_patch_apply_and_mbox(b"24 Nov 2023000000000000 22:13:20 +0000");
    fuzz_patch_apply_and_mbox(b"24 Nov 2023 22:13:20 +\xc3\xa912");
    fuzz_patch_apply_and_mbox(b"24 Nov 2023 22:13:20 +9999");
    // Tiny delta claiming a 128 MiB target size must not OOM or panic.
    fuzz_patch_apply_and_mbox(&[10, 0x80, 0x80, 0x80, 0x40, 0x01, b'x']);

    // 2026-12-06..2026-12-12 scheduled failures: NUL bytes in reftable ref names and symref targets.
    let ci_symref_nul: &[u8] = &[
        82, 69, 70, 84, 2, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 4, 115, 50, 53,
        54, 114, 0, 0, 210, 0, 35, 72, 69, 65, 68, 0, 15, 114, 101, 102, 31, 0, 0, 0, 97, 100, 115,
        47, 109, 97, 105, 110, 0, 123, 114, 101, 102, 115, 47, 104, 101, 97, 100, 115, 47, 108,
        105, 110, 107, 3, 15, 114, 101, 102, 115, 47, 104, 101, 97, 100, 115, 47, 109, 97, 105,
        110, 11, 33, 109, 97, 105, 110, 1, 45, 235, 50, 32, 129, 50, 201, 238, 19, 80, 47, 120, 71,
        149, 28, 54, 181, 232, 55, 124, 185, 224, 90, 232, 78, 101, 34, 242, 195, 252, 120, 10, 5,
        58, 116, 97, 103, 115, 47, 118, 49, 2, 86, 121, 110, 39, 248, 78, 142, 127, 225, 203, 145,
        255, 10, 0, 131, 161, 88, 115, 229, 10, 251, 123, 254, 245, 109, 214, 3, 202, 1, 158, 57,
        85, 45, 235, 50, 32, 129, 50, 201, 238, 19, 80, 47, 120, 71, 149, 28, 54, 181, 232, 55,
        124, 185, 224, 90, 232, 78, 101, 34, 242, 195, 252, 120, 10, 0, 0, 32, 0, 0, 55, 0, 2, 103,
        0, 1, 154, 120, 218, 99, 200, 244, 112, 117, 116, 97, 248, 15, 1, 127, 25, 8, 0, 221, 215,
        70, 10, 141, 70, 39, 223, 9, 7, 232, 87, 184, 79, 149, 48, 219, 250, 194, 188, 102, 231,
        131, 168, 23, 126, 169, 74, 159, 14, 255, 169, 224, 98, 9, 78, 77, 77, 17, 41, 6, 18, 14,
        169, 21, 137, 185, 5, 57, 169, 122, 153, 121, 101, 137, 57, 153, 41, 173, 215, 207, 247,
        251, 50, 234, 136, 39, 231, 231, 230, 102, 150, 40, 104, 89, 230, 101, 150, 100, 38, 230,
        104, 90, 41, 128, 84, 115, 49, 52, 56, 22, 165, 166, 21, 235, 103, 164, 38, 166, 20, 235,
        231, 100, 230, 101, 195, 220, 244, 155, 182, 110, 242, 99, 212, 97, 228, 226, 206, 204, 77,
        204, 204, 27, 4, 161, 192, 192, 194, 192, 208, 195, 192, 4, 0, 80, 249, 134, 95, 82, 69,
        70, 84, 2, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 4, 115, 50, 53, 54, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 210, 0, 0, 0, 0, 0, 0, 0, 0, 56, 244, 84, 13,
    ];
    fuzz_reftable(ci_symref_nul);

    for mut table in corpus_files("fuzz_reftable") {
        for name in [b"HEAD".as_slice(), b"refs/heads/main"] {
            let Some(start) = table.windows(name.len()).position(|bytes| bytes == name) else {
                continue;
            };
            table[start] = 0;
            fuzz_reftable(&table);
            table[start] = name[0];
        }
    }

    // JSON `\u+123` is rejected cleanly.
    fuzz_json_codec(br#""\u+123""#);
    assert!(git2_core::json::parse(br#""\u+123""#).is_err());
}
