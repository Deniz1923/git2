//! Shared Git-style option matching for delegated command classification.
//!
//! Git accepts any unambiguous prefix of a long option (`--upload-p` for
//! `--upload-pack`) and clusters short flags (`-qu`). Refusal checks must see the
//! same option the child would see, otherwise an abbreviation can bypass a guard.

use std::ffi::{OsStr, OsString};

/// Arguments before the first `--`, which is a path barrier rather than an option.
pub(crate) fn option_segment(args: &[OsString]) -> &[OsString] {
    let end = args
        .iter()
        .position(|arg| arg.as_os_str().as_encoded_bytes() == b"--")
        .unwrap_or(args.len());
    &args[..end]
}

/// Whether `arg` selects the long option `name` by exact spelling or unambiguous prefix.
///
/// `--name=value` and abbreviated `--pre=value` forms match. The comparison is
/// deliberately generous: a caller using this for a refusal should over-refuse rather
/// than let an abbreviation reach Git.
pub(crate) fn long_option(arg: &OsStr, name: &str) -> bool {
    let bytes = arg.as_encoded_bytes();
    let Some(rest) = bytes.strip_prefix(b"--") else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let option = match rest.iter().position(|byte| *byte == b'=') {
        Some(index) => &rest[..index],
        None => rest,
    };
    let canonical = name.strip_prefix("--").unwrap_or(name).as_bytes();
    !option.is_empty() && canonical.starts_with(option)
}

/// Whether `arg` is a long option whose value is the following argument.
pub(crate) fn long_option_takes_next(arg: &OsStr, name: &str) -> bool {
    long_option(arg, name) && !arg.as_encoded_bytes().contains(&b'=')
}

/// Whether `arg` contains short flag `flag` in a single-dash cluster.
pub(crate) fn short_option(arg: &OsStr, flag: u8) -> bool {
    let bytes = arg.as_encoded_bytes();
    bytes.len() > 1 && bytes[0] == b'-' && bytes[1] != b'-' && bytes[1..].contains(&flag)
}

/// Whether `arg` ends with short flag `flag`, so the following argument is its value.
pub(crate) fn short_option_takes_next(arg: &OsStr, flag: u8) -> bool {
    let bytes = arg.as_encoded_bytes();
    bytes.len() > 1 && bytes[0] == b'-' && bytes[1] != b'-' && bytes[bytes.len() - 1] == flag
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arg(value: &str) -> OsString {
        OsString::from(value)
    }

    #[test]
    fn long_options_accept_prefixes_and_values() {
        for value in ["--upload-pack", "--upload-p", "--upl", "--upl=helper"] {
            assert!(long_option(&arg(value), "--upload-pack"), "{value}");
        }
        assert!(!long_option(&arg("--upload-packs"), "--upload-pack"));
        assert!(!long_option(&arg("--other"), "--upload-pack"));
        assert!(long_option_takes_next(&arg("--remote"), "--remote"));
        assert!(!long_option_takes_next(&arg("--rem=."), "--remote"));
    }

    #[test]
    fn short_options_see_clusters() {
        assert!(short_option(&arg("-u"), b'u'));
        assert!(short_option(&arg("-qu"), b'u'));
        assert!(short_option(&arg("-uhelper"), b'u'));
        assert!(!short_option(&arg("--upload-pack"), b'u'));
        assert!(short_option_takes_next(&arg("-qb"), b'b'));
        assert!(!short_option_takes_next(&arg("-bmain"), b'b'));
    }

    #[test]
    fn option_segment_stops_at_barrier() {
        let args = [arg("--check"), arg("--"), arg("--reject")];
        assert_eq!(option_segment(&args), &args[..1]);
    }
}
