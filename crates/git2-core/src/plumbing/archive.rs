//! Native read-only `git2 archive` supporting `tar`, `tar.gz`/`tgz`, and `zip`.
//!
//! Reads trees directly from the object database, evaluates `.gitattributes`
//! `export-ignore` and `export-subst` rules, emits Git-identical ustar headers
//! with `pax_global_header` metadata and 10240-byte zero padding, and never
//! spawns `git`.

use std::ffi::OsString;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::BString;
use flate2::Compression;
use flate2::write::{DeflateEncoder, GzEncoder};

use crate::object::{Commit, GitOid, ObjectKind, Tag, Tree, TreeMode};
use crate::options::long_option;
use crate::pathspec::Pathspec;
use crate::refs;
use crate::repository::LocalRepository;
use crate::retention::MAX_OBJECT_BYTES;
use crate::store::{BoundedReader, ObjectStore};
use crate::{Error, Result};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArchiveFormat {
    Tar,
    TarGz,
    Zip,
}

impl ArchiveFormat {
    fn parse(s: &str) -> Result<Self> {
        match s {
            "tar" => Ok(Self::Tar),
            "tar.gz" | "tgz" => Ok(Self::TarGz),
            "zip" => Ok(Self::Zip),
            _ => Err(Error::UnsupportedRepository(format!(
                "Unknown archive format '{s}'"
            ))),
        }
    }

    fn from_output_path(path: &Path) -> Self {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.to_ascii_lowercase().ends_with(".tar.gz")
            || Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("tgz"))
        {
            Self::TarGz
        } else if Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
        {
            Self::Zip
        } else {
            Self::Tar
        }
    }
}

#[allow(clippy::struct_excessive_bools)]
struct ArchiveOptions {
    format: Option<ArchiveFormat>,
    output: Option<OsString>,
    prefix: Vec<u8>,
    list: bool,
    verbose: bool,
    worktree_attributes: bool,
    compression_level: u32,
    mtime: Option<u64>,
    help: bool,
    tree_ish: Option<String>,
    paths: Vec<OsString>,
}

fn parse_long_value(args: &[OsString], idx: &mut usize, name: &str) -> Result<Option<OsString>> {
    let bytes = args[*idx].as_bytes();
    let eq_prefix = format!("{name}=");
    if let Some(rest) = bytes.strip_prefix(eq_prefix.as_bytes()) {
        return Ok(Some(std::ffi::OsStr::from_bytes(rest).to_os_string()));
    }
    if bytes == name.as_bytes() {
        *idx += 1;
        let Some(val) = args.get(*idx) else {
            return Err(Error::UnsupportedRepository(format!(
                "option `{name}' requires a value"
            )));
        };
        return Ok(Some(val.clone()));
    }
    Ok(None)
}

/// Run native `git2 archive`.
#[allow(clippy::too_many_lines)]
pub fn run(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut opts = ArchiveOptions {
        format: None,
        output: None,
        prefix: Vec::new(),
        list: false,
        verbose: false,
        worktree_attributes: false,
        compression_level: 6,
        mtime: None,
        help: false,
        tree_ish: None,
        paths: Vec::new(),
    };

    let mut i = 0;
    let mut after_dashdash = false;
    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if !after_dashdash {
            if bytes == b"--" {
                after_dashdash = true;
                i += 1;
                continue;
            }
            if bytes == b"-h" || long_option(arg, "--help") {
                opts.help = true;
                i += 1;
                continue;
            }
            if bytes == b"-l" || long_option(arg, "--list") {
                opts.list = true;
                i += 1;
                continue;
            }
            if bytes == b"-v" || long_option(arg, "--verbose") {
                opts.verbose = true;
                i += 1;
                continue;
            }
            if long_option(arg, "--worktree-attributes") {
                opts.worktree_attributes = true;
                i += 1;
                continue;
            }
            if let Some(val) = parse_long_value(args, &mut i, "--format")? {
                opts.format = Some(ArchiveFormat::parse(&val.to_string_lossy())?);
                i += 1;
                continue;
            }
            if let Some(val) = parse_long_value(args, &mut i, "--output")? {
                opts.output = Some(val);
                i += 1;
                continue;
            }
            if bytes == b"-o" {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err(Error::UnsupportedRepository(
                        "option `-o' requires a value".to_owned(),
                    ));
                };
                opts.output = Some(val.clone());
                i += 1;
                continue;
            }
            if let Some(rest) = bytes.strip_prefix(b"-o")
                && !rest.is_empty()
            {
                opts.output = Some(std::ffi::OsStr::from_bytes(rest).to_os_string());
                i += 1;
                continue;
            }
            if let Some(val) = parse_long_value(args, &mut i, "--prefix")? {
                opts.prefix = val.as_bytes().to_vec();
                i += 1;
                continue;
            }
            if let Some(val) = parse_long_value(args, &mut i, "--mtime")? {
                let s = val.to_string_lossy();
                let secs: u64 = s.parse().map_err(|_| {
                    Error::UnsupportedRepository(format!("invalid --mtime value `{s}`"))
                })?;
                opts.mtime = Some(secs);
                i += 1;
                continue;
            }
            if bytes.len() == 2 && bytes[0] == b'-' && bytes[1].is_ascii_digit() {
                opts.compression_level = u32::from(bytes[1] - b'0');
                i += 1;
                continue;
            }
            if bytes.starts_with(b"-") && bytes.len() > 1 {
                return Err(Error::UnsupportedRepository(format!(
                    "unknown archive option: {}",
                    arg.to_string_lossy()
                )));
            }
        }

        if opts.tree_ish.is_none() {
            opts.tree_ish = Some(arg.to_string_lossy().into_owned());
        } else {
            opts.paths.push(arg.clone());
        }
        i += 1;
    }

    if opts.help {
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(
            stderr,
            "usage: git2 archive [<options>] <tree-ish> [<path>...]"
        );
        return Ok(129);
    }

    if opts.list {
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "tar")?;
        writeln!(stdout, "tgz")?;
        writeln!(stdout, "tar.gz")?;
        writeln!(stdout, "zip")?;
        return Ok(0);
    }

    let tree_ish = opts.tree_ish.as_deref().ok_or_else(|| {
        Error::UnsupportedRepository("archive requires a <tree-ish> argument".to_owned())
    })?;

    let repo = LocalRepository::discover(cwd)?;
    let format = opts.format.unwrap_or_else(|| {
        opts.output.as_ref().map_or(ArchiveFormat::Tar, |p| {
            ArchiveFormat::from_output_path(Path::new(p))
        })
    });

    let store = ObjectStore::open(repo.git_dir())?;
    let mut reader = store.bounded_reader(MAX_OBJECT_BYTES)?;

    let (tree_oid, commit_info) = resolve_tree_and_commit(&repo, &mut reader, tree_ish)?;
    let has_pathspec = !opts.paths.is_empty();
    let pathspec = if has_pathspec {
        Pathspec::parse(repo.workdir(), cwd, &opts.paths)?
    } else {
        Pathspec::default()
    };

    let mtime = opts.mtime.unwrap_or_else(|| {
        commit_info.as_ref().map_or_else(current_unix_secs, |c| {
            u64::try_from(c.commit.committer.timestamp.max(0)).unwrap_or(0)
        })
    });

    let mut entries = Vec::new();
    let mut dir_attr_stack: Vec<Vec<AttrRule>> = Vec::new();
    if opts.worktree_attributes {
        let wt_attrs = repo.workdir().join(".gitattributes");
        if let Ok(bytes) = std::fs::read(&wt_attrs) {
            dir_attr_stack.push(parse_attr_rules(&bytes));
        }
    }

    collect_archive_entries(
        &mut reader,
        tree_oid,
        &[],
        has_pathspec,
        &pathspec,
        &mut dir_attr_stack,
        &mut entries,
    )?;

    let compression = Compression::new(opts.compression_level.min(9));
    let mut buffer = Vec::new();

    match format {
        ArchiveFormat::Tar => {
            write_tar(
                &mut buffer,
                &mut reader,
                &opts.prefix,
                commit_info.as_ref(),
                mtime,
                opts.verbose,
                &entries,
            )?;
        }
        ArchiveFormat::TarGz => {
            let mut gz = GzEncoder::new(&mut buffer, compression);
            write_tar(
                &mut gz,
                &mut reader,
                &opts.prefix,
                commit_info.as_ref(),
                mtime,
                opts.verbose,
                &entries,
            )?;
            gz.finish()?;
        }
        ArchiveFormat::Zip => {
            write_zip(
                &mut buffer,
                &mut reader,
                &opts.prefix,
                commit_info.as_ref(),
                mtime,
                compression,
                opts.verbose,
                &entries,
            )?;
        }
    }

    if let Some(out_path) = &opts.output {
        let target = Path::new(out_path);
        let resolved = if target.is_absolute() {
            target.to_path_buf()
        } else {
            cwd.join(target)
        };
        let file = File::create(resolved)?;
        let mut bw = BufWriter::new(file);
        bw.write_all(&buffer)?;
        bw.flush()?;
    } else {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&buffer)?;
        stdout.flush()?;
    }

    Ok(0)
}

struct ResolvedCommit {
    oid: GitOid,
    commit: Commit,
}

fn resolve_tree_and_commit(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    rev: &str,
) -> Result<(GitOid, Option<ResolvedCommit>)> {
    let mut oid = refs::resolve_revision_oid(repo, rev, false)?;
    for _ in 0..16 {
        let raw = reader.read(oid)?;
        match raw.kind {
            ObjectKind::Commit => {
                let commit = Commit::parse(&raw.data)?;
                let tree = commit.tree;
                return Ok((tree, Some(ResolvedCommit { oid, commit })));
            }
            ObjectKind::Tree => return Ok((oid, None)),
            ObjectKind::Tag => {
                let tag = Tag::parse(&raw.data)?;
                oid = tag.object;
            }
            ObjectKind::Blob => {
                return Err(Error::UnsupportedRepository(format!(
                    "not a tree object: {rev}"
                )));
            }
        }
    }
    Err(Error::CorruptObject(
        "tag chain exceeds depth limit".to_owned(),
    ))
}

struct ArchiveEntry {
    rel_path: BString,
    mode: TreeMode,
    oid: GitOid,
    export_subst: bool,
}

#[derive(Clone)]
struct AttrRule {
    pattern: BString,
    export_ignore: Option<bool>,
    export_subst: Option<bool>,
}

fn parse_attr_rules(bytes: &[u8]) -> Vec<AttrRule> {
    let mut rules = Vec::new();
    for line in bytes.split(|&b| b == b'\n') {
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() || trimmed.starts_with(b"#") {
            continue;
        }
        let mut parts = trimmed
            .split(|&b| b.is_ascii_whitespace())
            .filter(|p| !p.is_empty());
        let Some(pat) = parts.next() else {
            continue;
        };
        let mut rule = AttrRule {
            pattern: BString::from(pat),
            export_ignore: None,
            export_subst: None,
        };
        for attr in parts {
            match attr {
                b"export-ignore" => rule.export_ignore = Some(true),
                b"-export-ignore" => rule.export_ignore = Some(false),
                b"export-subst" => rule.export_subst = Some(true),
                b"-export-subst" => rule.export_subst = Some(false),
                _ => {}
            }
        }
        if rule.export_ignore.is_some() || rule.export_subst.is_some() {
            rules.push(rule);
        }
    }
    rules
}

fn eval_attrs(
    rules_stack: &[Vec<AttrRule>],
    name: &[u8],
    rel: &[u8],
    is_dir: bool,
) -> (bool, bool) {
    let mut ignored = false;
    let mut subst = false;
    for rules in rules_stack {
        for rule in rules {
            let pat = rule.pattern.as_slice();
            let dir_only = pat.ends_with(b"/");
            let clean_pat = pat.strip_suffix(b"/").unwrap_or(pat);
            if dir_only && !is_dir {
                continue;
            }
            let target = if clean_pat.contains(&b'/') { rel } else { name };
            if glob_match(clean_pat, target) {
                if let Some(v) = rule.export_ignore {
                    ignored = v;
                }
                if let Some(v) = rule.export_subst {
                    subst = v;
                }
            }
        }
    }
    (ignored, subst)
}

fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let (mut star_p, mut star_t) = (None, 0);
    while t < text.len() {
        if p < pat.len() && (pat[p] == b'?' || pat[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == b'*' {
            star_p = Some(p);
            star_t = t;
            p += 1;
        } else if let Some(sp) = star_p {
            p = sp + 1;
            star_t += 1;
            t = star_t;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

fn collect_archive_entries(
    reader: &mut BoundedReader,
    tree_oid: GitOid,
    prefix: &[u8],
    has_pathspec: bool,
    pathspec: &Pathspec,
    attr_stack: &mut Vec<Vec<AttrRule>>,
    out: &mut Vec<ArchiveEntry>,
) -> Result<()> {
    let raw = reader.read_expected(tree_oid, ObjectKind::Tree)?;
    let tree = Tree::parse(&raw)?;

    let mut pushed_attr = false;
    for entry in &tree.entries {
        if entry.name.as_slice() == b".gitattributes"
            && !matches!(entry.mode, TreeMode::Directory | TreeMode::Gitlink)
        {
            let blob = reader.read_expected(entry.oid, ObjectKind::Blob)?;
            attr_stack.push(parse_attr_rules(&blob));
            pushed_attr = true;
            break;
        }
    }

    for entry in &tree.entries {
        let mut rel = Vec::with_capacity(prefix.len() + entry.name.len() + 1);
        rel.extend_from_slice(prefix);
        if !prefix.is_empty() {
            rel.push(b'/');
        }
        rel.extend_from_slice(entry.name.as_slice());

        let is_dir = matches!(entry.mode, TreeMode::Directory | TreeMode::Gitlink);
        let (ignored, subst) = eval_attrs(attr_stack, entry.name.as_slice(), &rel, is_dir);
        if ignored {
            continue;
        }

        if entry.mode == TreeMode::Directory {
            if pathspec.matches(&rel, true) {
                let mut sub = Vec::new();
                collect_archive_entries(
                    reader,
                    entry.oid,
                    &rel,
                    has_pathspec,
                    pathspec,
                    attr_stack,
                    &mut sub,
                )?;
                if !has_pathspec || !sub.is_empty() {
                    out.push(ArchiveEntry {
                        rel_path: BString::from(rel),
                        mode: TreeMode::Directory,
                        oid: entry.oid,
                        export_subst: false,
                    });
                    out.extend(sub);
                }
            }
        } else if pathspec.matches(&rel, entry.mode == TreeMode::Gitlink) {
            out.push(ArchiveEntry {
                rel_path: BString::from(rel),
                mode: entry.mode,
                oid: entry.oid,
                export_subst: subst,
            });
        }
    }

    if pushed_attr {
        attr_stack.pop();
    }
    Ok(())
}

fn apply_export_subst(
    data: Vec<u8>,
    commit: Option<&ResolvedCommit>,
    reader: &mut BoundedReader,
) -> Vec<u8> {
    let Some(c) = commit else {
        return data;
    };
    let Ok(text) = std::str::from_utf8(&data) else {
        return data;
    };
    if !text.contains("$Format:") {
        return data;
    }
    let full_hex = c.oid.to_hex().clone();
    let short_hex = reader.unique_prefix(c.oid, 7);
    let subject = c
        .commit
        .message
        .split(|&b| b == b'\n')
        .next()
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .unwrap_or_default();
    let replaced = text
        .replace("$Format:%H$", &full_hex)
        .replace("$Format:%h$", &short_hex)
        .replace("$Format:%s$", &subject);
    replaced.into_bytes()
}

#[allow(clippy::too_many_lines)]
fn write_tar<W: Write>(
    writer: &mut W,
    reader: &mut BoundedReader,
    prefix: &[u8],
    commit: Option<&ResolvedCommit>,
    mtime: u64,
    verbose: bool,
    entries: &[ArchiveEntry],
) -> Result<()> {
    let mut written: u64 = 0;

    if let Some(c) = commit {
        let hex = c.oid.to_hex();
        let line_body = format!("comment={hex}\n");
        let mut total_len = line_body.len() + 2;
        loop {
            let candidate = format!("{total_len} {line_body}");
            if candidate.len() == total_len {
                write_tar_header_and_data(
                    writer,
                    b"pax_global_header",
                    *b"0000666\0",
                    b'g',
                    b"",
                    mtime,
                    candidate.as_bytes(),
                    &mut written,
                )?;
                break;
            }
            total_len = candidate.len();
        }
    }

    if prefix.ends_with(b"/") {
        if verbose {
            let mut stderr = std::io::stderr().lock();
            let _ = stderr.write_all(prefix);
            let _ = stderr.write_all(b"\n");
        }
        write_tar_header_and_data(
            writer,
            prefix,
            *b"0000775\0",
            b'5',
            b"",
            mtime,
            b"",
            &mut written,
        )?;
    }

    for entry in entries {
        let mut full_path = Vec::with_capacity(prefix.len() + entry.rel_path.len() + 1);
        full_path.extend_from_slice(prefix);
        full_path.extend_from_slice(entry.rel_path.as_slice());
        if matches!(entry.mode, TreeMode::Directory | TreeMode::Gitlink) {
            full_path.push(b'/');
        }
        if verbose {
            let mut stderr = std::io::stderr().lock();
            let _ = stderr.write_all(&full_path);
            let _ = stderr.write_all(b"\n");
        }

        match entry.mode {
            TreeMode::Directory | TreeMode::Gitlink => {
                write_tar_header_and_data(
                    writer,
                    &full_path,
                    *b"0000775\0",
                    b'5',
                    b"",
                    mtime,
                    b"",
                    &mut written,
                )?;
            }
            TreeMode::Symlink => {
                let target = reader.read_expected(entry.oid, ObjectKind::Blob)?;
                write_tar_header_and_data(
                    writer,
                    &full_path,
                    *b"0000777\0",
                    b'2',
                    &target,
                    mtime,
                    b"",
                    &mut written,
                )?;
            }
            TreeMode::Executable | TreeMode::File => {
                let raw = reader.read_expected(entry.oid, ObjectKind::Blob)?;
                let data = if entry.export_subst {
                    apply_export_subst(raw, commit, reader)
                } else {
                    raw
                };
                let mode = if entry.mode == TreeMode::Executable {
                    *b"0000775\0"
                } else {
                    *b"0000664\0"
                };
                write_tar_header_and_data(
                    writer,
                    &full_path,
                    mode,
                    b'0',
                    b"",
                    mtime,
                    &data,
                    &mut written,
                )?;
            }
        }
    }

    // Two EOF 512-byte blocks plus padding to a 10240-byte record boundary.
    let eof_and_pad = {
        let after_two = written + 1024;
        let rem = after_two % 10240;
        let extra = if rem == 0 { 0 } else { 10240 - rem };
        1024 + extra
    };
    let zeros = [0_u8; 512];
    let mut rem = eof_and_pad;
    while rem > 0 {
        let chunk = usize::try_from(rem).unwrap_or(zeros.len()).min(zeros.len());
        writer.write_all(&zeros[..chunk])?;
        rem -= chunk as u64;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_tar_header_and_data<W: Write>(
    writer: &mut W,
    path: &[u8],
    mode: [u8; 8],
    typeflag: u8,
    linkname: &[u8],
    mtime: u64,
    data: &[u8],
    written: &mut u64,
) -> Result<()> {
    let (ustar_name, ustar_prefix) = split_ustar_path(path);
    let needs_pax = ustar_name.is_none() || linkname.len() > 100 || data.len() > 0o7_777_777_777;

    if needs_pax {
        let mut pax_payload = Vec::new();
        if path.len() > 100 {
            append_pax_record(&mut pax_payload, b"path", path);
        }
        if linkname.len() > 100 {
            append_pax_record(&mut pax_payload, b"linkpath", linkname);
        }
        if data.len() > 0o7_777_777_777 {
            append_pax_record(&mut pax_payload, b"size", data.len().to_string().as_bytes());
        }
        let mut pax_hdr_path = b"PaxHeader/".to_vec();
        pax_hdr_path.extend_from_slice(&path[..path.len().min(80)]);
        write_ustar_block(
            writer,
            &pax_hdr_path,
            &[],
            *b"0000666\0",
            b'x',
            b"",
            mtime,
            pax_payload.len(),
            written,
        )?;
        write_padded_data(writer, &pax_payload, written)?;
    }

    let (name_field, prefix_field) = match (ustar_name, ustar_prefix) {
        (Some(n), Some(p)) => (n, p),
        (Some(n), None) => (n, &[][..]),
        _ => (&path[..path.len().min(100)], &[][..]),
    };
    let link_field = &linkname[..linkname.len().min(100)];
    write_ustar_block(
        writer,
        name_field,
        prefix_field,
        mode,
        typeflag,
        link_field,
        mtime,
        data.len(),
        written,
    )?;
    write_padded_data(writer, data, written)?;
    Ok(())
}

fn append_pax_record(buf: &mut Vec<u8>, key: &[u8], val: &[u8]) {
    let body_len = 1 + key.len() + 1 + val.len() + 1;
    let mut total = body_len + 1;
    loop {
        let prefix = total.to_string();
        if prefix.len() + body_len == total {
            buf.extend_from_slice(prefix.as_bytes());
            buf.push(b' ');
            buf.extend_from_slice(key);
            buf.push(b'=');
            buf.extend_from_slice(val);
            buf.push(b'\n');
            return;
        }
        total = prefix.len() + body_len;
    }
}

fn split_ustar_path(path: &[u8]) -> (Option<&[u8]>, Option<&[u8]>) {
    if path.len() <= 100 {
        return (Some(path), None);
    }
    if path.len() > 256 {
        return (None, None);
    }
    for (idx, &b) in path.iter().enumerate() {
        if b == b'/' && idx > 0 && idx <= 155 && path.len() - idx - 1 <= 100 {
            return (Some(&path[idx + 1..]), Some(&path[..idx]));
        }
    }
    (None, None)
}

#[allow(clippy::too_many_arguments)]
fn write_ustar_block<W: Write>(
    writer: &mut W,
    name: &[u8],
    prefix: &[u8],
    mode: [u8; 8],
    typeflag: u8,
    linkname: &[u8],
    mtime: u64,
    size: usize,
    written: &mut u64,
) -> Result<()> {
    let mut blk = [0_u8; 512];
    blk[..name.len().min(100)].copy_from_slice(&name[..name.len().min(100)]);
    blk[100..108].copy_from_slice(&mode);
    blk[108..116].copy_from_slice(b"0000000\0");
    blk[116..124].copy_from_slice(b"0000000\0");
    let size_oct = format!("{:011o}\0", size.min(0o77_777_777_777));
    blk[124..136].copy_from_slice(size_oct.as_bytes());
    let mtime_oct = format!("{mtime:011o}\0");
    blk[136..148].copy_from_slice(&mtime_oct.as_bytes()[..12]);
    blk[148..156].fill(b' ');
    blk[156] = typeflag;
    blk[157..157 + linkname.len().min(100)].copy_from_slice(&linkname[..linkname.len().min(100)]);
    blk[257..265].copy_from_slice(b"ustar\x0000");
    blk[265..269].copy_from_slice(b"root");
    blk[297..301].copy_from_slice(b"root");
    blk[329..337].copy_from_slice(b"0000000\0");
    blk[337..345].copy_from_slice(b"0000000\0");
    blk[345..345 + prefix.len().min(155)].copy_from_slice(&prefix[..prefix.len().min(155)]);

    let sum: u32 = blk.iter().map(|&b| u32::from(b)).sum();
    let chk = format!("{sum:07o}\0");
    blk[148..156].copy_from_slice(chk.as_bytes());
    writer.write_all(&blk)?;
    *written += 512;
    Ok(())
}

fn write_padded_data<W: Write>(writer: &mut W, data: &[u8], written: &mut u64) -> Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    writer.write_all(data)?;
    let rem = data.len() % 512;
    if rem != 0 {
        let pad = 512 - rem;
        let zeros = [0_u8; 512];
        writer.write_all(&zeros[..pad])?;
        *written += (data.len() + pad) as u64;
    } else {
        *written += data.len() as u64;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn write_zip<W: Write>(
    writer: &mut W,
    reader: &mut BoundedReader,
    prefix: &[u8],
    commit: Option<&ResolvedCommit>,
    mtime: u64,
    compression: Compression,
    verbose: bool,
    entries: &[ArchiveEntry],
) -> Result<()> {
    struct CentralRecord {
        offset: u32,
        crc: u32,
        comp_size: u32,
        uncomp_size: u32,
        method: u16,
        ext_attrs: u32,
        name: Vec<u8>,
    }

    let mut records = Vec::new();
    let mut offset: u32 = 0;
    let (dos_time, dos_date) = unix_to_dos_time(mtime);

    if prefix.ends_with(b"/") {
        let name = prefix.to_vec();
        if verbose {
            let mut stderr = std::io::stderr().lock();
            let _ = stderr.write_all(&name);
            let _ = stderr.write_all(b"\n");
        }
        let ext_attrs = 0o040_775_u32 << 16;
        offset += write_zip_local_header(writer, &name, 0, 0, 0, 0, dos_time, dos_date)?;
        records.push(CentralRecord {
            offset: 0,
            crc: 0,
            comp_size: 0,
            uncomp_size: 0,
            method: 0,
            ext_attrs,
            name,
        });
    }

    for entry in entries {
        let mut full_path = Vec::with_capacity(prefix.len() + entry.rel_path.len() + 1);
        full_path.extend_from_slice(prefix);
        full_path.extend_from_slice(entry.rel_path.as_slice());
        if matches!(entry.mode, TreeMode::Directory | TreeMode::Gitlink) {
            full_path.push(b'/');
        }
        if verbose {
            let mut stderr = std::io::stderr().lock();
            let _ = stderr.write_all(&full_path);
            let _ = stderr.write_all(b"\n");
        }

        let (payload, ext_attrs) = match entry.mode {
            TreeMode::Directory | TreeMode::Gitlink => (Vec::new(), 0o040_775_u32 << 16),
            TreeMode::Symlink => (
                reader.read_expected(entry.oid, ObjectKind::Blob)?,
                0o120_777_u32 << 16,
            ),
            TreeMode::Executable => {
                let raw = reader.read_expected(entry.oid, ObjectKind::Blob)?;
                let data = if entry.export_subst {
                    apply_export_subst(raw, commit, reader)
                } else {
                    raw
                };
                (data, 0o100_775_u32 << 16)
            }
            TreeMode::File => {
                let raw = reader.read_expected(entry.oid, ObjectKind::Blob)?;
                let data = if entry.export_subst {
                    apply_export_subst(raw, commit, reader)
                } else {
                    raw
                };
                (data, 0o100_664_u32 << 16)
            }
        };

        let crc = crc32fast::hash(&payload);
        let uncomp_size = u32::try_from(payload.len()).map_err(|_| {
            Error::UnsupportedRepository("archive entry exceeds 4 GiB zip limit".to_owned())
        })?;
        let (method, body) = if payload.is_empty() || entry.mode == TreeMode::Symlink {
            (0_u16, payload)
        } else {
            let mut enc = DeflateEncoder::new(Vec::new(), compression);
            enc.write_all(&payload)?;
            let comp = enc.finish()?;
            if comp.len() < payload.len() {
                (8_u16, comp)
            } else {
                (0_u16, payload)
            }
        };
        let comp_size = u32::try_from(body.len()).map_err(|_| {
            Error::UnsupportedRepository("archive entry exceeds 4 GiB zip limit".to_owned())
        })?;

        let local_offset = offset;
        offset += write_zip_local_header(
            writer,
            &full_path,
            method,
            crc,
            comp_size,
            uncomp_size,
            dos_time,
            dos_date,
        )?;
        writer.write_all(&body)?;
        offset += comp_size;

        records.push(CentralRecord {
            offset: local_offset,
            crc,
            comp_size,
            uncomp_size,
            method,
            ext_attrs,
            name: full_path,
        });
    }

    let cd_offset = offset;
    let mut cd_size: u32 = 0;
    for rec in &records {
        let mut hdr = Vec::with_capacity(46 + rec.name.len());
        let name_len = u16::try_from(rec.name.len())
            .map_err(|_| Error::UnsupportedRepository("zip path exceeds 64 KiB".to_owned()))?;
        hdr.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
        hdr.extend_from_slice(&0x0314_u16.to_le_bytes());
        hdr.extend_from_slice(&20_u16.to_le_bytes());
        hdr.extend_from_slice(&0x0800_u16.to_le_bytes());
        hdr.extend_from_slice(&rec.method.to_le_bytes());
        hdr.extend_from_slice(&dos_time.to_le_bytes());
        hdr.extend_from_slice(&dos_date.to_le_bytes());
        hdr.extend_from_slice(&rec.crc.to_le_bytes());
        hdr.extend_from_slice(&rec.comp_size.to_le_bytes());
        hdr.extend_from_slice(&rec.uncomp_size.to_le_bytes());
        hdr.extend_from_slice(&name_len.to_le_bytes());
        hdr.extend_from_slice(&0_u16.to_le_bytes());
        hdr.extend_from_slice(&0_u16.to_le_bytes());
        hdr.extend_from_slice(&0_u16.to_le_bytes());
        hdr.extend_from_slice(&0_u16.to_le_bytes());
        hdr.extend_from_slice(&rec.ext_attrs.to_le_bytes());
        hdr.extend_from_slice(&rec.offset.to_le_bytes());
        hdr.extend_from_slice(&rec.name);
        writer.write_all(&hdr)?;
        cd_size += u32::try_from(hdr.len()).unwrap_or(0);
    }

    let rec_count = u16::try_from(records.len())
        .map_err(|_| Error::UnsupportedRepository("zip exceeds 65535 entries".to_owned()))?;
    let comment_bytes: Vec<u8> = commit
        .map(|c| c.oid.to_hex().clone().into_bytes())
        .unwrap_or_default();
    let comment_len = u16::try_from(comment_bytes.len()).unwrap_or(0);
    let mut eocd = Vec::with_capacity(22 + comment_bytes.len());
    eocd.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
    eocd.extend_from_slice(&0_u16.to_le_bytes());
    eocd.extend_from_slice(&0_u16.to_le_bytes());
    eocd.extend_from_slice(&rec_count.to_le_bytes());
    eocd.extend_from_slice(&rec_count.to_le_bytes());
    eocd.extend_from_slice(&cd_size.to_le_bytes());
    eocd.extend_from_slice(&cd_offset.to_le_bytes());
    eocd.extend_from_slice(&comment_len.to_le_bytes());
    eocd.extend_from_slice(&comment_bytes);
    writer.write_all(&eocd)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_zip_local_header<W: Write>(
    writer: &mut W,
    name: &[u8],
    method: u16,
    crc: u32,
    comp_size: u32,
    uncomp_size: u32,
    dos_time: u16,
    dos_date: u16,
) -> Result<u32> {
    let name_len = u16::try_from(name.len())
        .map_err(|_| Error::UnsupportedRepository("zip path exceeds 64 KiB".to_owned()))?;
    let mut hdr = Vec::with_capacity(30 + name.len());
    hdr.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
    hdr.extend_from_slice(&20_u16.to_le_bytes());
    hdr.extend_from_slice(&0x0800_u16.to_le_bytes());
    hdr.extend_from_slice(&method.to_le_bytes());
    hdr.extend_from_slice(&dos_time.to_le_bytes());
    hdr.extend_from_slice(&dos_date.to_le_bytes());
    hdr.extend_from_slice(&crc.to_le_bytes());
    hdr.extend_from_slice(&comp_size.to_le_bytes());
    hdr.extend_from_slice(&uncomp_size.to_le_bytes());
    hdr.extend_from_slice(&name_len.to_le_bytes());
    hdr.extend_from_slice(&0_u16.to_le_bytes());
    hdr.extend_from_slice(name);
    writer.write_all(&hdr)?;
    Ok(u32::try_from(hdr.len()).unwrap_or(0))
}

fn unix_to_dos_time(secs: u64) -> (u16, u16) {
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    let hour = u16::try_from(rem / 3600).unwrap_or(0);
    let min = u16::try_from((rem % 3600) / 60).unwrap_or(0);
    let sec = u16::try_from((rem % 60) / 2).unwrap_or(0);
    let time = (hour << 11) | (min << 5) | sec;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = u16::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let m = u16::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    if m <= 2 {
        y += 1;
    }
    let dos_year = u16::try_from((y - 1980).clamp(0, 127)).unwrap_or(0);
    let date = (dos_year << 9) | (m << 5) | d;
    (time, date)
}

fn current_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
