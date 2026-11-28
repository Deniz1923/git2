//! Signing of commit and tag payloads through strict-argv signer programs.
//!
//! Only `openpgp` (`gpg.program`) and `ssh` (`gpg.ssh.program`) are supported. Signing happens
//! before a mutation plan reaches the pending journal: a failing or missing signer therefore
//! leaves refs, the index, and Git objects untouched. Signer programs are invoked with explicit
//! argument vectors, with the payload on standard input and output captured in memory; no shell
//! is involved.

use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::ffi::OsStringExt;
use std::process::{Command, Stdio};

use bstr::{BStr, BString, ByteSlice};

use crate::object::Signature;
use crate::repository::LocalRepository;
use crate::{Error, Result};

/// How a command decides whether to sign the object it is about to create.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignRequest<'a> {
    /// Follow repository configuration (`commit.gpgSign` / `tag.gpgSign`).
    Configured,
    /// Sign explicitly, optionally overriding the key (`-S[<keyid>]` / `-u <keyid>`).
    Sign(Option<&'a str>),
    /// Never sign, overriding configuration (`--no-gpg-sign`).
    NoSign,
}

impl<'a> SignRequest<'a> {
    /// Return the explicit key override, if one was supplied on the command line.
    #[must_use]
    pub fn key_override(self) -> Option<&'a str> {
        match self {
            Self::Sign(key) => key,
            Self::Configured | Self::NoSign => None,
        }
    }
}

/// The resolved signing decision for one object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SigningChoice {
    /// Do not add a signature.
    Unsigned,
    /// Sign with the configured (or overridden) key.
    Signed {
        /// Explicit key, if supplied on the command line.
        key: Option<BString>,
        /// Configuration option that requested signing, for actionable errors.
        config_hint: Option<&'static str>,
    },
}

/// Resolve whether a commit should be signed from a request and `commit.gpgSign`.
pub(crate) fn resolve_commit_signing(
    repo: &LocalRepository,
    request: SignRequest<'_>,
) -> SigningChoice {
    let configured = repo.inner.config_snapshot().boolean("commit.gpgSign") == Some(true);
    resolve_signing(request, "commit.gpgSign", configured)
}

/// Resolve whether an annotated tag should be signed from a request and tag configuration.
pub(crate) fn resolve_tag_signing(
    repo: &LocalRepository,
    request: SignRequest<'_>,
) -> SigningChoice {
    let config = repo.inner.config_snapshot();
    let tag_sign = config.boolean("tag.gpgSign") == Some(true);
    let force_sign = config.boolean("tag.forceSignAnnotated") == Some(true);
    if tag_sign {
        resolve_signing(request, "tag.gpgSign", true)
    } else if force_sign {
        resolve_signing(request, "tag.forceSignAnnotated", true)
    } else {
        resolve_signing(request, "tag.gpgSign", false)
    }
}

fn resolve_signing(
    request: SignRequest<'_>,
    config_key: &'static str,
    configured_sign: bool,
) -> SigningChoice {
    match request {
        SignRequest::Sign(key) => SigningChoice::Signed {
            key: key.map(BString::from),
            config_hint: None,
        },
        SignRequest::Configured if configured_sign => SigningChoice::Signed {
            key: None,
            config_hint: Some(config_key),
        },
        SignRequest::NoSign | SignRequest::Configured => SigningChoice::Unsigned,
    }
}

/// Sign an unsigned commit or tag payload and return the signature bytes.
///
/// The returned bytes contain no trailing newline, so callers can place them in a multi-line
/// commit header or append them to a tag message.
pub(crate) fn sign_payload(
    repo: &LocalRepository,
    payload: &[u8],
    choice: &SigningChoice,
    ident: &Signature,
    context: &str,
) -> Result<BString> {
    let SigningChoice::Signed { key, config_hint } = choice else {
        return Err(Error::UnsupportedRepository(format!(
            "{context} signing was requested without a signing decision"
        )));
    };
    let hint = config_hint
        .map(|name| format!(" (requested by `{name}`)"))
        .unwrap_or_default();
    let config = repo.inner.config_snapshot();
    let format_value = config.string("gpg.format");
    let format: &BStr = format_value
        .as_deref()
        .unwrap_or_else(|| BStr::new(b"openpgp"));
    if format.eq_ignore_ascii_case(b"openpgp") {
        let program_value = config.string("gpg.program");
        let program: &BStr = program_value
            .as_deref()
            .unwrap_or_else(|| BStr::new(b"gpg"));
        let key = match key.as_ref() {
            Some(key) => key.clone(),
            None => match config.string("user.signingKey") {
                Some(configured) => BString::from(configured.as_bytes()),
                None => BString::from(ident_key(ident)),
            },
        };
        let key = validate_key(key.as_slice(), "user.signingKey")?;
        let args: [&[u8]; 3] = [b"--status-fd=2", b"-bsau", key];
        let (stdout, stderr) = run_signer(program.as_bytes(), &args, payload, context)
            .map_err(|error| signer_failure(context, &hint, &error))?;
        if !stderr
            .split(|byte| *byte == b'\n')
            .any(|line| line.starts_with(b"[GNUPG:] SIG_CREATED"))
        {
            return Err(Error::UnsupportedRepository(format!(
                "{context} signing{hint} failed: signer did not report `[GNUPG:] SIG_CREATED`"
            )));
        }
        finish_signature(&stdout, context, &hint)
    } else if format.eq_ignore_ascii_case(b"ssh") {
        let program_value = config.string("gpg.ssh.program");
        let program: &BStr = program_value
            .as_deref()
            .unwrap_or_else(|| BStr::new(b"ssh-keygen"));
        let key = match key.as_ref() {
            Some(key) => key.clone(),
            None => match config.string("user.signingKey") {
                Some(configured) => BString::from(configured.as_bytes()),
                None => {
                    return Err(Error::UnsupportedRepository(format!(
                        "{context} signing{hint} requires `user.signingKey` to name a private key file; \
                         `gpg.ssh.defaultKeyCommand` and literal `key::` keys are not supported"
                    )));
                }
            },
        };
        if key.starts_with(b"key::") {
            return Err(Error::UnsupportedRepository(format!(
                "{context} signing{hint} refuses literal `key::` keys; configure `user.signingKey` as a private key file path"
            )));
        }
        let key = validate_key(key.as_slice(), "user.signingKey")?;
        let args: [&[u8]; 6] = [b"-Y", b"sign", b"-n", b"git", b"-f", key];
        let (stdout, _) = run_signer(program.as_bytes(), &args, payload, context)
            .map_err(|error| signer_failure(context, &hint, &error))?;
        if stdout.find(b"-----BEGIN SSH SIGNATURE-----").is_none()
            || stdout.find(b"-----END SSH SIGNATURE-----").is_none()
        {
            return Err(Error::UnsupportedRepository(format!(
                "{context} signing{hint} failed: signer did not produce an SSH signature"
            )));
        }
        finish_signature(&stdout, context, &hint)
    } else {
        Err(Error::UnsupportedRepository(format!(
            "unsupported `gpg.format` value {:?}; only `openpgp` and `ssh` are supported",
            format.to_str_lossy()
        )))
    }
}

fn ident_key(ident: &Signature) -> Vec<u8> {
    let mut key = Vec::with_capacity(ident.name.len() + ident.email.len() + 3);
    key.extend_from_slice(ident.name.as_slice());
    key.extend_from_slice(b" <");
    key.extend_from_slice(ident.email.as_slice());
    key.push(b'>');
    key
}

fn validate_key<'a>(key: &'a [u8], label: &str) -> Result<&'a [u8]> {
    if key.is_empty() {
        return Err(Error::UnsupportedRepository(format!(
            "{label} cannot be empty"
        )));
    }
    if key.contains(&0) {
        return Err(Error::UnsupportedRepository(format!(
            "{label} cannot contain NUL bytes"
        )));
    }
    if key.starts_with(b"-") {
        return Err(Error::UnsupportedRepository(format!(
            "{label} must not start with `-`"
        )));
    }
    Ok(key)
}

fn run_signer(
    program: &[u8],
    args: &[&[u8]],
    payload: &[u8],
    context: &str,
) -> Result<(Vec<u8>, Vec<u8>)> {
    if program.is_empty() || program.contains(&0) || program.starts_with(b"-") {
        return Err(Error::UnsupportedRepository(format!(
            "{context} signer program must be a non-empty path not starting with `-`"
        )));
    }
    let mut command = Command::new(OsString::from_vec(program.to_vec()));
    for arg in args {
        if arg.contains(&0) {
            return Err(Error::UnsupportedRepository(format!(
                "{context} signer arguments cannot contain NUL bytes"
            )));
        }
        command.arg(OsString::from_vec(arg.to_vec()));
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| signer_spawn_error(context, program, &error))?;
    if let Some(stdin) = child.stdin.as_mut() {
        match stdin.write_all(payload) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {}
            Err(error) => return Err(error.into()),
        }
    }
    drop(child.stdin.take());
    let output = child.wait_with_output()?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let code = output
            .status
            .code()
            .map_or_else(|| "signal".to_owned(), |code| code.to_string());
        return Err(Error::UnsupportedRepository(format!(
            "{context} signer exited with status {code}{}",
            if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            }
        )));
    }
    Ok((output.stdout, output.stderr))
}

fn signer_failure(context: &str, hint: &str, error: &Error) -> Error {
    Error::UnsupportedRepository(format!("{context} signing{hint} failed: {error}"))
}

fn signer_spawn_error(context: &str, program: &[u8], error: &io::Error) -> Error {
    Error::UnsupportedRepository(format!(
        "could not start {context} signer program {:?}: {error}",
        BString::from(program)
    ))
}

fn finish_signature(output: &[u8], context: &str, hint: &str) -> Result<BString> {
    let mut end = output.len();
    while end > 0 && matches!(output[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    let signature = &output[..end];
    if signature.is_empty() || signature.contains(&0) {
        return Err(Error::UnsupportedRepository(format!(
            "{context} signing{hint} produced an empty or invalid signature"
        )));
    }
    Ok(BString::from(signature))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ident_key_uses_committer_identity() {
        let ident = Signature {
            name: BString::from("Ada Lovelace"),
            email: BString::from("ada@example.invalid"),
            timestamp: 0,
            timezone_offset_minutes: 0,
        };
        assert_eq!(ident_key(&ident), b"Ada Lovelace <ada@example.invalid>");
    }

    #[test]
    fn signatures_drop_only_trailing_newlines() {
        assert_eq!(
            finish_signature(b"sig\n\n", "commit", "").unwrap(),
            BString::from("sig")
        );
        assert!(finish_signature(b"\n", "commit", "").is_err());
    }
}
