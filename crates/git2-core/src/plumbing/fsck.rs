//! Native read-only `git2 fsck` object database, pack, ref, and index audit.
//!
//! Operates strictly read-only against the repository object store, refs, and
//! index; never spawns `git` and never writes into `.git/lost-found` or `.git/git2`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufReader, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::BString;
use sha1::{Digest as _, Sha1};
use sha2::Sha256;

use crate::object::{Commit, GitOid, ObjectFormat, ObjectKind, RawObject, Tag, Tree, TreeMode};
use crate::options::long_option;
use crate::reflog;
use crate::refs;
use crate::repository::{LocalRepository, decode_index_in, validate_index_with};
use crate::retention::MAX_OBJECT_BYTES;
use crate::shallow;
use crate::store::ObjectStore;
use crate::{Error, Result};

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct FsckOptions {
    full: bool,
    strict: bool,
    connectivity_only: bool,
    show_root: bool,
    show_tags: bool,
    show_unreachable: bool,
    show_dangling: bool,
    cache_roots: bool,
    include_reflogs: bool,
    name_objects: bool,
    help: bool,
    explicit_heads: Vec<String>,
}

/// Run native `git2 fsck`.
#[allow(clippy::too_many_lines)]
pub fn run(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut opts = FsckOptions {
        show_dangling: true,
        include_reflogs: true,
        full: true,
        ..FsckOptions::default()
    };
    let mut after_dashdash = false;

    for arg in args {
        let bytes = arg.as_bytes();
        if !after_dashdash {
            if bytes == b"--" {
                after_dashdash = true;
                continue;
            }
            if bytes == b"-h" || long_option(arg, "--help") {
                opts.help = true;
                continue;
            }
            if long_option(arg, "--full") {
                opts.full = true;
                continue;
            }
            if long_option(arg, "--no-full") {
                opts.full = false;
                continue;
            }
            if long_option(arg, "--strict") {
                opts.strict = true;
                continue;
            }
            if long_option(arg, "--no-strict") {
                opts.strict = false;
                continue;
            }
            if long_option(arg, "--connectivity-only") {
                opts.connectivity_only = true;
                continue;
            }
            if long_option(arg, "--root") {
                opts.show_root = true;
                continue;
            }
            if long_option(arg, "--tags") {
                opts.show_tags = true;
                continue;
            }
            if long_option(arg, "--unreachable") {
                opts.show_unreachable = true;
                continue;
            }
            if long_option(arg, "--no-unreachable") {
                opts.show_unreachable = false;
                continue;
            }
            if long_option(arg, "--dangling") {
                opts.show_dangling = true;
                continue;
            }
            if long_option(arg, "--no-dangling") {
                opts.show_dangling = false;
                continue;
            }
            if long_option(arg, "--cache") {
                opts.cache_roots = true;
                continue;
            }
            if long_option(arg, "--no-reflogs") {
                opts.include_reflogs = false;
                continue;
            }
            if long_option(arg, "--name-objects") {
                opts.name_objects = true;
                continue;
            }
            if long_option(arg, "--progress")
                || long_option(arg, "--no-progress")
                || long_option(arg, "--references")
                || bytes == b"-v"
                || long_option(arg, "--verbose")
            {
                continue;
            }
            if bytes.starts_with(b"-") && bytes.len() > 1 {
                return Err(Error::UnsupportedRepository(format!(
                    "unknown fsck option: {}",
                    arg.to_string_lossy()
                )));
            }
        }
        opts.explicit_heads.push(arg.to_string_lossy().into_owned());
    }

    if opts.help {
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "usage: git2 fsck [<options>] [<object>...]");
        return Ok(129);
    }

    let repo = LocalRepository::discover(cwd)?;
    let format = repo.object_format();
    let store = ObjectStore::open(repo.git_dir())?;
    let mut reader = store.bounded_reader(MAX_OBJECT_BYTES)?;
    let objects_dir = repo.common_dir().join("objects");

    let mut errors: u32 = 0;
    let mut warnings: Vec<String> = Vec::new();
    let mut out_lines: Vec<String> = Vec::new();

    // 1. Enumerate and verify all loose objects + packed objects.
    let mut present_objects: BTreeMap<GitOid, ObjectKind> = BTreeMap::new();
    let mut object_children: BTreeMap<GitOid, Vec<(ObjectKind, GitOid)>> = BTreeMap::new();
    let mut root_commits: Vec<GitOid> = Vec::new();
    let mut tags_found: Vec<(GitOid, BString)> = Vec::new();

    let mut candidate_oids: BTreeSet<GitOid> = BTreeSet::new();
    collect_loose_oids(
        &objects_dir,
        format,
        &mut candidate_oids,
        &mut errors,
        &mut out_lines,
    )?;
    verify_packs(
        &objects_dir,
        format,
        &mut candidate_oids,
        &mut errors,
        &mut out_lines,
    )?;

    for oid in candidate_oids {
        match reader.read_physical(oid) {
            Ok(raw) => {
                present_objects.insert(oid, raw.kind);
                let mut children = Vec::new();
                if let Err(err) = inspect_object(
                    oid,
                    &raw,
                    opts.strict,
                    opts.connectivity_only,
                    &mut children,
                    &mut root_commits,
                    &mut tags_found,
                    &mut warnings,
                ) {
                    errors |= 4;
                    out_lines.push(format!("error in {} {oid}: {err}", raw.kind));
                }
                object_children.insert(oid, children);
            }
            Err(err) => {
                errors |= 4;
                out_lines.push(format!("error: object {oid} could not be read: {err}"));
            }
        }
    }

    // 2. Gather reachability roots and validate repository index.
    let mut roots: BTreeSet<GitOid> = BTreeSet::new();
    if opts.explicit_heads.is_empty() {
        gather_repo_roots(
            &repo,
            opts.include_reflogs,
            opts.cache_roots,
            &mut roots,
            &mut errors,
            &mut out_lines,
        )?;
    } else {
        for rev in &opts.explicit_heads {
            match refs::resolve_revision_oid(&repo, rev, false) {
                Ok(oid) => {
                    roots.insert(oid);
                }
                Err(err) => {
                    errors |= 2;
                    out_lines.push(format!("error: invalid head object {rev}: {err}"));
                }
            }
        }
    }

    let idx_path = repo.git_dir().join("index");
    if idx_path.exists() {
        match fs::read(&idx_path)
            .map_err(Error::from)
            .and_then(|bytes| decode_index_in(&bytes, format))
            .and_then(|idx| validate_index_with(&idx, true))
        {
            Ok(()) => {}
            Err(err) => {
                errors |= 4;
                out_lines.push(format!("error: invalid index: {err}"));
            }
        }
    }

    // 3. Walk reachability from roots (honoring shallow boundaries).
    let shallow_set = shallow::read_shallow_set(repo.common_dir(), format)?;
    let mut reachable: BTreeSet<GitOid> = BTreeSet::new();
    let mut queue: VecDeque<GitOid> = roots.iter().copied().collect();

    while let Some(oid) = queue.pop_front() {
        if !reachable.insert(oid) {
            continue;
        }
        if let std::collections::btree_map::Entry::Vacant(e) = present_objects.entry(oid) {
            if let Ok(raw) = reader.read_physical(oid) {
                e.insert(raw.kind);
                let mut children = Vec::new();
                if let Err(err) = inspect_object(
                    oid,
                    &raw,
                    opts.strict,
                    opts.connectivity_only,
                    &mut children,
                    &mut root_commits,
                    &mut tags_found,
                    &mut warnings,
                ) {
                    errors |= 4;
                    out_lines.push(format!("error in {} {oid}: {err}", raw.kind));
                }
                object_children.insert(oid, children);
            } else {
                errors |= 2;
                out_lines.push(format!("missing object {oid}"));
                continue;
            }
        }

        if let Some(children) = object_children.get(&oid) {
            let is_shallow = shallow_set.contains(&oid)
                && present_objects.get(&oid) == Some(&ObjectKind::Commit);
            for &(child_kind, child_oid) in children {
                if is_shallow && child_kind == ObjectKind::Commit {
                    continue;
                }
                if !present_objects.contains_key(&child_oid) {
                    errors |= 2;
                    let parent_kind = present_objects.get(&oid).map_or("object", |k| match k {
                        ObjectKind::Blob => "blob",
                        ObjectKind::Tree => "tree",
                        ObjectKind::Commit => "commit",
                        ObjectKind::Tag => "tag",
                    });
                    out_lines.push(format!(
                        "broken link from {parent_kind} {oid} to {child_kind} {child_oid}"
                    ));
                    out_lines.push(format!("missing {child_kind} {child_oid}"));
                } else if !reachable.contains(&child_oid) {
                    queue.push_back(child_oid);
                }
            }
        }
    }

    // 4. Dangling & unreachable diagnostics.
    let mut unreachable_oids: BTreeSet<GitOid> = BTreeSet::new();
    for &oid in present_objects.keys() {
        if !reachable.contains(&oid) {
            unreachable_oids.insert(oid);
        }
    }

    let mut referenced_among_unreachable: BTreeSet<GitOid> = BTreeSet::new();
    for &oid in &unreachable_oids {
        if let Some(children) = object_children.get(&oid) {
            for &(_, child_oid) in children {
                if unreachable_oids.contains(&child_oid) {
                    referenced_among_unreachable.insert(child_oid);
                }
            }
        }
    }

    if opts.show_dangling || opts.show_unreachable {
        for &oid in &unreachable_oids {
            let kind = present_objects.get(&oid).map_or("object", |k| match k {
                ObjectKind::Blob => "blob",
                ObjectKind::Tree => "tree",
                ObjectKind::Commit => "commit",
                ObjectKind::Tag => "tag",
            });
            if !referenced_among_unreachable.contains(&oid) {
                if opts.show_dangling {
                    out_lines.push(format!("dangling {kind} {oid}"));
                } else if opts.show_unreachable {
                    out_lines.push(format!("unreachable {kind} {oid}"));
                }
            } else if opts.show_unreachable {
                out_lines.push(format!("unreachable {kind} {oid}"));
            }
        }
    }

    if opts.show_root {
        for oid in root_commits {
            out_lines.push(format!("root {oid}"));
        }
    }
    if opts.show_tags {
        for (oid, name) in tags_found {
            out_lines.push(format!("tagged commit {oid} ({name})"));
        }
    }

    let mut stdout = std::io::stdout().lock();
    for line in &out_lines {
        writeln!(stdout, "{line}")?;
    }
    stdout.flush()?;

    if !warnings.is_empty() {
        let mut stderr = std::io::stderr().lock();
        for w in &warnings {
            writeln!(stderr, "warning: {w}")?;
        }
        if opts.strict {
            errors |= 4;
        }
    }

    Ok(if errors == 0 {
        0
    } else {
        i32::try_from(errors.min(7)).unwrap_or(1)
    })
}

fn collect_loose_oids(
    objects_dir: &Path,
    format: ObjectFormat,
    out: &mut BTreeSet<GitOid>,
    errors: &mut u32,
    lines: &mut Vec<String>,
) -> Result<()> {
    let entries = match fs::read_dir(objects_dir) {
        Ok(e) => e,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for dir_entry in entries {
        let dir_entry = dir_entry?;
        let name = dir_entry.file_name();
        let name_bytes = name.as_bytes();
        if name_bytes.len() != 2 || !name_bytes.iter().all(u8::is_ascii_hexdigit) {
            continue;
        }
        let sub_path = dir_entry.path();
        if fs::symlink_metadata(&sub_path)?.file_type().is_symlink() {
            *errors |= 4;
            lines.push(format!(
                "error: object directory {} must not be a symlink",
                sub_path.display()
            ));
            continue;
        }
        for file_entry in fs::read_dir(&sub_path)? {
            let file_entry = file_entry?;
            let fname = file_entry.file_name();
            let fbytes = fname.as_bytes();
            if fbytes.starts_with(b"tmp_obj_") {
                continue;
            }
            let expected_rem = format.hex_len().saturating_sub(2);
            if fbytes.len() != expected_rem || !fbytes.iter().all(u8::is_ascii_hexdigit) {
                continue;
            }
            let mut full = Vec::with_capacity(format.hex_len());
            full.extend_from_slice(name_bytes);
            full.extend_from_slice(fbytes);
            if let Ok(oid) = GitOid::from_hex_for(&full, format) {
                out.insert(oid);
            }
        }
    }
    Ok(())
}

fn verify_packs(
    objects_dir: &Path,
    format: ObjectFormat,
    out: &mut BTreeSet<GitOid>,
    errors: &mut u32,
    lines: &mut Vec<String>,
) -> Result<()> {
    let pack_dir = objects_dir.join("pack");
    let entries = match fs::read_dir(&pack_dir) {
        Ok(e) => e,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };

    let mut idx_paths = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) == Some("idx") {
            idx_paths.push(path);
        }
    }
    idx_paths.sort();

    for idx_path in idx_paths {
        let pack_path = idx_path.with_extension("pack");
        if !pack_path.exists() {
            *errors |= 4;
            lines.push(format!(
                "error: pack index {} missing matching .pack file",
                idx_path.display()
            ));
            continue;
        }
        if let Err(err) = verify_file_trailer(&idx_path, format) {
            *errors |= 4;
            lines.push(format!(
                "error: pack index {} checksum mismatch: {err}",
                idx_path.display()
            ));
            continue;
        }
        if let Err(err) = verify_file_trailer(&pack_path, format) {
            *errors |= 4;
            lines.push(format!(
                "error: packfile {} checksum mismatch: {err}",
                pack_path.display()
            ));
            continue;
        }
        match gix_pack::Bundle::at(&idx_path, format.to_gix()) {
            Ok(bundle) => {
                for i in 0..bundle.index.num_objects() {
                    if let Ok(oid) =
                        GitOid::from_raw(bundle.index.oid_at_index(i).as_bytes(), format)
                    {
                        out.insert(oid);
                    }
                }
            }
            Err(err) => {
                *errors |= 4;
                lines.push(format!(
                    "error: cannot open pack bundle {}: {err}",
                    idx_path.display()
                ));
            }
        }
    }
    Ok(())
}

fn verify_file_trailer(path: &Path, format: ObjectFormat) -> Result<()> {
    let hash_len = format.raw_len();
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(Error::UnsupportedRepository(format!(
            "{} must be a regular file",
            path.display()
        )));
    }
    let len = usize::try_from(meta.len())
        .map_err(|_| Error::CorruptObject(format!("{} too large", path.display())))?;
    if len <= hash_len {
        return Err(Error::CorruptObject(format!(
            "{} truncated (size {len})",
            path.display()
        )));
    }
    let body_len = len - hash_len;
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut buf = vec![0_u8; 64 * 1024];
    let mut remaining = body_len;
    match format {
        ObjectFormat::Sha1 => {
            let mut hasher = Sha1::new();
            while remaining > 0 {
                let to_read = remaining.min(buf.len());
                let n = reader.read(&mut buf[..to_read])?;
                if n == 0 {
                    return Err(Error::CorruptObject("unexpected EOF".to_owned()));
                }
                hasher.update(&buf[..n]);
                remaining -= n;
            }
            let mut trailer = vec![0_u8; hash_len];
            reader.read_exact(&mut trailer)?;
            if hasher.finalize().as_slice() != trailer.as_slice() {
                return Err(Error::CorruptObject("SHA-1 trailer mismatch".to_owned()));
            }
        }
        ObjectFormat::Sha256 => {
            let mut hasher = Sha256::new();
            while remaining > 0 {
                let to_read = remaining.min(buf.len());
                let n = reader.read(&mut buf[..to_read])?;
                if n == 0 {
                    return Err(Error::CorruptObject("unexpected EOF".to_owned()));
                }
                hasher.update(&buf[..n]);
                remaining -= n;
            }
            let mut trailer = vec![0_u8; hash_len];
            reader.read_exact(&mut trailer)?;
            if hasher.finalize().as_slice() != trailer.as_slice() {
                return Err(Error::CorruptObject("SHA-256 trailer mismatch".to_owned()));
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn inspect_object(
    oid: GitOid,
    raw: &RawObject,
    strict: bool,
    _connectivity_only: bool,
    children: &mut Vec<(ObjectKind, GitOid)>,
    root_commits: &mut Vec<GitOid>,
    tags_found: &mut Vec<(GitOid, BString)>,
    warnings: &mut Vec<String>,
) -> Result<()> {
    match raw.kind {
        ObjectKind::Blob => Ok(()),
        ObjectKind::Commit => {
            let commit = Commit::parse(&raw.data)?;
            children.push((ObjectKind::Tree, commit.tree));
            if commit.parents.is_empty() {
                root_commits.push(oid);
            }
            for &p in &commit.parents {
                children.push((ObjectKind::Commit, p));
            }
            if commit.author.name.is_empty() && strict {
                warnings.push(format!("commit {oid}: missing author name"));
            }
            if commit.committer.name.is_empty() && strict {
                warnings.push(format!("commit {oid}: missing committer name"));
            }
            Ok(())
        }
        ObjectKind::Tree => {
            let tree = Tree::parse(&raw.data)?;
            let mut prev_name: Option<&[u8]> = None;
            for entry in &tree.entries {
                let name = entry.name.as_slice();
                if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
                    return Err(Error::CorruptObject(format!(
                        "invalid tree entry name {:?}",
                        entry.name
                    )));
                }
                if name.eq_ignore_ascii_case(b".git") {
                    let msg = format!("tree {oid}: contains forbidden `.git` entry");
                    if strict {
                        return Err(Error::CorruptObject(msg));
                    }
                    warnings.push(msg);
                }
                if let Some(prev) = prev_name
                    && prev == name
                {
                    let msg = format!("tree {oid}: duplicate entry `{}`", entry.name);
                    if strict {
                        return Err(Error::CorruptObject(msg));
                    }
                    warnings.push(msg);
                }
                prev_name = Some(name);
                match entry.mode {
                    TreeMode::Directory => children.push((ObjectKind::Tree, entry.oid)),
                    TreeMode::File | TreeMode::Executable | TreeMode::Symlink => {
                        children.push((ObjectKind::Blob, entry.oid));
                    }
                    TreeMode::Gitlink => {}
                }
            }
            Ok(())
        }
        ObjectKind::Tag => {
            let tag = Tag::parse(&raw.data)?;
            children.push((tag.object_kind, tag.object));
            tags_found.push((oid, tag.name));
            Ok(())
        }
    }
}

fn gather_repo_roots(
    repo: &LocalRepository,
    include_reflogs: bool,
    include_cache: bool,
    roots: &mut BTreeSet<GitOid>,
    errors: &mut u32,
    lines: &mut Vec<String>,
) -> Result<()> {
    let format = repo.object_format();
    let all_refs = refs::read_refs_with_prefix(repo, b"refs/")?;
    for oid in all_refs.values() {
        roots.insert(*oid);
    }

    for name in [
        "HEAD",
        "ORIG_HEAD",
        "FETCH_HEAD",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_HEAD",
    ] {
        match refs::resolve_revision_oid(repo, name, false) {
            Ok(oid) => {
                roots.insert(oid);
            }
            Err(_) => {
                if name != "HEAD" {
                    let p = repo.git_dir().join(name);
                    if p.exists() && name != "FETCH_HEAD" {
                        *errors |= 2;
                        lines.push(format!("error: dangling or corrupt ref {name}"));
                    }
                }
            }
        }
    }

    if include_reflogs {
        let mut reflog_names: Vec<BString> = Vec::with_capacity(all_refs.len() + 1);
        reflog_names.push(BString::from("HEAD"));
        for suffix in all_refs.keys() {
            let mut full = b"refs/".to_vec();
            full.extend_from_slice(suffix.as_slice());
            reflog_names.push(BString::from(full));
        }
        for refname in reflog_names {
            if let Ok(Some(entries)) = reflog::read_reflog(repo, refname.as_slice()) {
                for entry in entries {
                    if !entry.old_oid.is_zero() {
                        roots.insert(entry.old_oid);
                    }
                    if !entry.new_oid.is_zero() {
                        roots.insert(entry.new_oid);
                    }
                }
            }
        }
    }

    if include_cache {
        let idx_path = repo.git_dir().join("index");
        if let Ok(bytes) = fs::read(&idx_path)
            && let Ok(index) = decode_index_in(&bytes, format)
        {
            for entry in index.entries() {
                if let Ok(oid) = GitOid::from_raw(entry.id.as_bytes(), format) {
                    roots.insert(oid);
                }
            }
        }
    }

    Ok(())
}
