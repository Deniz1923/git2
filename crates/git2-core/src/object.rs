//! Byte-safe representations of Git object data.

use std::fmt;
use std::str::FromStr;

use bstr::BString;
use sha1::{Digest as _, Sha1};
use sha2::Sha256;

use crate::{Error, Result};

const SHA1_LEN: usize = 20;
const SHA1_HEX_LEN: usize = SHA1_LEN * 2;
const SHA256_LEN: usize = 32;
const SHA256_HEX_LEN: usize = SHA256_LEN * 2;
const MAX_OID_LEN: usize = SHA256_LEN;

/// The object hashing algorithm used by a repository.
///
/// Git records this choice in `extensions.objectFormat`. SHA-1 repositories use 20-byte object
/// IDs and 40 hexadecimal characters; SHA-256 repositories use 32 bytes and 64 characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ObjectFormat {
    /// Git's original SHA-1 object format.
    Sha1,
    /// The SHA-256 object format enabled by `git init --object-format=sha256`.
    Sha256,
}

impl ObjectFormat {
    /// Length of a raw object ID in bytes.
    #[must_use]
    pub const fn raw_len(self) -> usize {
        match self {
            Self::Sha1 => SHA1_LEN,
            Self::Sha256 => SHA256_LEN,
        }
    }

    /// Length of a hexadecimal object ID in characters.
    #[must_use]
    pub const fn hex_len(self) -> usize {
        self.raw_len() * 2
    }

    /// The one-byte code stored in versioned recovery records.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Sha1 => 1,
            Self::Sha256 => 2,
        }
    }

    /// Parse the object-format byte stored in versioned recovery records.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] for an unknown code.
    pub fn from_code(code: u8) -> Result<Self> {
        match code {
            1 => Ok(Self::Sha1),
            2 => Ok(Self::Sha256),
            other => Err(Error::CorruptRecovery(format!(
                "unknown Git object format code {other}"
            ))),
        }
    }

    /// Convert from gix's hash kind.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedRepository`] if gix reports an unknown hash.
    pub fn from_gix(kind: gix::hash::Kind) -> Result<Self> {
        match kind {
            gix::hash::Kind::Sha1 => Ok(Self::Sha1),
            gix::hash::Kind::Sha256 => Ok(Self::Sha256),
            _ => Err(Error::UnsupportedRepository(
                "unsupported Git object hash".to_owned(),
            )),
        }
    }

    /// Convert to gix's hash kind.
    #[must_use]
    pub const fn to_gix(self) -> gix::hash::Kind {
        match self {
            Self::Sha1 => gix::hash::Kind::Sha1,
            Self::Sha256 => gix::hash::Kind::Sha256,
        }
    }

    /// Return the all-zero object ID for this format.
    #[must_use]
    pub fn zero(self) -> GitOid {
        GitOid {
            format: self,
            bytes: [0; MAX_OID_LEN],
        }
    }

    /// Parse a full hexadecimal object ID, requiring the given format.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOid`] if `hex` is not exactly this format's hexadecimal length or
    /// contains a non-hexadecimal byte.
    pub fn parse_hex(self, hex: &[u8]) -> Result<GitOid> {
        GitOid::from_hex_for(hex, self)
    }
}

impl fmt::Display for ObjectFormat {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
        })
    }
}

/// A validated Git object identifier carrying its own hash format.
///
/// The format is part of the value so ids are never silently reinterpreted when a repository's
/// `extensions.objectFormat` is known.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitOid {
    format: ObjectFormat,
    bytes: [u8; MAX_OID_LEN],
}

impl GitOid {
    /// Construct a SHA-1 identifier from its raw 20-byte digest.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; SHA1_LEN]) -> Self {
        let mut raw = [0_u8; MAX_OID_LEN];
        let mut index = 0;
        while index < SHA1_LEN {
            raw[index] = bytes[index];
            index += 1;
        }
        Self {
            format: ObjectFormat::Sha1,
            bytes: raw,
        }
    }

    /// Construct a SHA-256 identifier from its raw 32-byte digest.
    #[must_use]
    pub const fn from_sha256(bytes: [u8; SHA256_LEN]) -> Self {
        Self {
            format: ObjectFormat::Sha256,
            bytes,
        }
    }

    /// Construct an identifier from raw bytes and an explicit object format.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOid`] if `bytes` is not the format's raw length.
    pub fn from_raw(bytes: &[u8], format: ObjectFormat) -> Result<Self> {
        let mut raw = [0_u8; MAX_OID_LEN];
        let len = format.raw_len();
        if bytes.len() != len {
            return Err(Error::InvalidOid(format!(
                "expected {len} raw object bytes for {format}, got {}",
                bytes.len()
            )));
        }
        raw[..len].copy_from_slice(bytes);
        Ok(Self { format, bytes: raw })
    }

    /// Return this identifier's hash format.
    #[must_use]
    pub const fn format(self) -> ObjectFormat {
        self.format
    }

    /// Return the raw digest bytes (20 for SHA-1, 32 for SHA-256).
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.format.raw_len()]
    }

    /// Return true when every digest byte is zero.
    #[must_use]
    pub fn is_zero(self) -> bool {
        self.as_slice().iter().all(|byte| *byte == 0)
    }

    /// Parse a full hexadecimal object identifier, inferring the format from its length.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOid`] if `hex` is not exactly 40 or 64 hexadecimal bytes.
    pub fn from_hex(hex: &[u8]) -> Result<Self> {
        let format = match hex.len() {
            SHA1_HEX_LEN => ObjectFormat::Sha1,
            SHA256_HEX_LEN => ObjectFormat::Sha256,
            other => {
                return Err(Error::InvalidOid(format!(
                    "expected {SHA1_HEX_LEN} or {SHA256_HEX_LEN} hexadecimal characters, got {other}"
                )));
            }
        };
        Self::from_hex_for(hex, format)
    }

    /// Parse a full hexadecimal object identifier with an explicitly known format.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidOid`] if `hex` is not the format's exact length or contains a
    /// non-hexadecimal byte.
    pub fn from_hex_for(hex: &[u8], format: ObjectFormat) -> Result<Self> {
        let hex_len = format.hex_len();
        if hex.len() != hex_len {
            return Err(Error::InvalidOid(format!(
                "expected {hex_len} hexadecimal characters for {format}, got {}",
                hex.len()
            )));
        }
        let mut raw = [0_u8; MAX_OID_LEN];
        for (index, pair) in hex.as_chunks::<2>().0.iter().enumerate() {
            raw[index] = (decode_nibble(pair[0])? << 4) | decode_nibble(pair[1])?;
        }
        Ok(Self { format, bytes: raw })
    }

    /// Format the identifier as lowercase hexadecimal.
    #[must_use]
    pub fn to_hex(self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut output = String::with_capacity(self.format.hex_len());
        for byte in self.as_slice() {
            output.push(char::from(HEX[usize::from(byte >> 4)]));
            output.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        output
    }
}

impl fmt::Debug for GitOid {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("GitOid")
            .field(&self.to_hex())
            .finish()
    }
}

impl fmt::Display for GitOid {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_hex())
    }
}

impl FromStr for GitOid {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        Self::from_hex(value.as_bytes())
    }
}

fn decode_nibble(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(Error::InvalidOid(format!(
            "invalid hexadecimal byte 0x{byte:02x}"
        ))),
    }
}

/// The four object kinds supported by Git.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectKind {
    Blob,
    Tree,
    Commit,
    Tag,
}

impl ObjectKind {
    /// Return the canonical object-header spelling.
    #[must_use]
    pub const fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::Blob => b"blob",
            Self::Tree => b"tree",
            Self::Commit => b"commit",
            Self::Tag => b"tag",
        }
    }

    /// Parse the object-header spelling.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptObject`] for an unknown object kind.
    pub fn from_bytes(value: &[u8]) -> Result<Self> {
        match value {
            b"blob" => Ok(Self::Blob),
            b"tree" => Ok(Self::Tree),
            b"commit" => Ok(Self::Commit),
            b"tag" => Ok(Self::Tag),
            _ => Err(Error::CorruptObject(format!(
                "unknown object kind {:?}",
                BString::from(value)
            ))),
        }
    }
}

impl fmt::Display for ObjectKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(std::str::from_utf8(self.as_bytes()).expect("object kinds are ASCII"))
    }
}

/// A decoded Git object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawObject {
    pub kind: ObjectKind,
    pub data: Vec<u8>,
}

impl RawObject {
    /// Compute the SHA-1 identifier Git assigns to this object.
    #[must_use]
    pub fn id(&self) -> GitOid {
        hash_object(self.kind, &self.data)
    }

    /// Compute this object's identifier with an explicit repository object format.
    #[must_use]
    pub fn id_in(&self, format: ObjectFormat) -> GitOid {
        hash_object_in(self.kind, &self.data, format)
    }

    /// Produce the bytes Git hashes and compresses for a loose object.
    #[must_use]
    pub fn canonical_bytes(&self) -> Vec<u8> {
        canonical_object_bytes(self.kind, &self.data)
    }
}

/// Produce the canonical `"<kind> <length>\0<data>"` byte sequence.
#[must_use]
pub fn canonical_object_bytes(kind: ObjectKind, data: &[u8]) -> Vec<u8> {
    let length = data.len().to_string();
    let mut output = Vec::with_capacity(kind.as_bytes().len() + length.len() + data.len() + 2);
    output.extend_from_slice(kind.as_bytes());
    output.push(b' ');
    output.extend_from_slice(length.as_bytes());
    output.push(0);
    output.extend_from_slice(data);
    output
}

/// Hash object data exactly as Git does for SHA-1 repositories.
#[must_use]
pub fn hash_object(kind: ObjectKind, data: &[u8]) -> GitOid {
    hash_object_in(kind, data, ObjectFormat::Sha1)
}

/// Hash object data using the repository's declared object format.
///
/// The canonical `<kind> <length>\0<data>` framing is identical for both formats; only the
/// digest algorithm and resulting identifier length change.
#[must_use]
pub fn hash_object_in(kind: ObjectKind, data: &[u8], format: ObjectFormat) -> GitOid {
    // Build the canonical header without assuming anything about `data`'s contents.
    let length = data.len().to_string();
    let prefix = [kind.as_bytes(), b" ", length.as_bytes(), b"\0"].concat();
    let mut raw = [0_u8; MAX_OID_LEN];
    match format {
        ObjectFormat::Sha1 => {
            let mut hasher = Sha1::new();
            hasher.update(&prefix);
            hasher.update(data);
            let digest = hasher.finalize();
            raw[..SHA1_LEN].copy_from_slice(&digest);
        }
        ObjectFormat::Sha256 => {
            let mut hasher = Sha256::new();
            hasher.update(&prefix);
            hasher.update(data);
            let digest = hasher.finalize();
            raw[..SHA256_LEN].copy_from_slice(&digest);
        }
    }
    GitOid { format, bytes: raw }
}

/// Incrementally hash canonical object bytes with the repository's object format.
pub(crate) struct ObjectHasher {
    format: ObjectFormat,
    sha1: Option<Sha1>,
    sha256: Option<Sha256>,
}

impl ObjectHasher {
    /// Create a hasher for `format`.
    #[must_use]
    pub(crate) fn new(format: ObjectFormat) -> Self {
        Self {
            format,
            sha1: (format == ObjectFormat::Sha1).then(Sha1::new),
            sha256: (format == ObjectFormat::Sha256).then(Sha256::new),
        }
    }

    /// Feed another chunk of canonical object bytes into the digest.
    pub(crate) fn update(&mut self, bytes: &[u8]) {
        if let Some(hasher) = &mut self.sha1 {
            hasher.update(bytes);
        }
        if let Some(hasher) = &mut self.sha256 {
            hasher.update(bytes);
        }
    }

    /// Finish and return the object identifier.
    #[must_use]
    pub(crate) fn finish(self) -> GitOid {
        let mut raw = [0_u8; MAX_OID_LEN];
        match self.format {
            ObjectFormat::Sha1 => {
                let hasher = self.sha1.expect("SHA-1 hasher is initialized");
                raw[..SHA1_LEN].copy_from_slice(&hasher.finalize());
            }
            ObjectFormat::Sha256 => {
                let hasher = self.sha256.expect("SHA-256 hasher is initialized");
                raw[..SHA256_LEN].copy_from_slice(&hasher.finalize());
            }
        }
        GitOid {
            format: self.format,
            bytes: raw,
        }
    }
}

/// Parse uncompressed canonical loose-object bytes.
///
/// # Errors
///
/// Returns [`Error::CorruptObject`] if the header, kind, length, or payload is malformed.
pub fn parse_canonical_object(bytes: &[u8]) -> Result<RawObject> {
    let (kind, data) = canonical_object_parts(bytes)?;
    Ok(RawObject {
        kind,
        data: data.to_vec(),
    })
}

pub(crate) fn canonical_object_parts(bytes: &[u8]) -> Result<(ObjectKind, &[u8])> {
    let nul = bytes
        .iter()
        .position(|byte| *byte == 0)
        .ok_or_else(|| Error::CorruptObject("object header has no NUL terminator".to_owned()))?;
    let header = &bytes[..nul];
    let space = header
        .iter()
        .position(|byte| *byte == b' ')
        .ok_or_else(|| Error::CorruptObject("object header has no length".to_owned()))?;
    let kind = ObjectKind::from_bytes(&header[..space])?;
    let length = &header[space + 1..];
    if !length.iter().all(u8::is_ascii_digit) || (length.len() > 1 && length[0] == b'0') {
        return Err(Error::CorruptObject(
            "object length is not canonical".to_owned(),
        ));
    }
    let declared = std::str::from_utf8(length)
        .map_err(|_| Error::CorruptObject("object length is not ASCII".to_owned()))?
        .parse::<usize>()
        .map_err(|_| Error::CorruptObject("object length is invalid".to_owned()))?;
    let data = &bytes[nul + 1..];
    if declared != data.len() {
        return Err(Error::CorruptObject(format!(
            "object declares {declared} bytes but contains {}",
            data.len()
        )));
    }
    Ok((kind, data))
}

/// A byte-safe Git identity and timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signature {
    pub name: BString,
    pub email: BString,
    pub timestamp: i64,
    pub timezone_offset_minutes: i16,
}

impl Signature {
    /// Parse the value of an `author` or `committer` header.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptObject`] if identity, timestamp, or timezone fields are malformed.
    pub fn parse(value: &[u8]) -> Result<Self> {
        let email_end = value
            .iter()
            .rposition(|byte| *byte == b'>')
            .ok_or_else(|| Error::CorruptObject("signature has no closing '>'".to_owned()))?;
        let email_start = value[..email_end]
            .iter()
            .rposition(|byte| *byte == b'<')
            .ok_or_else(|| Error::CorruptObject("signature has no opening '<'".to_owned()))?;
        let name = trim_ascii_end(&value[..email_start]);
        let tail = trim_ascii_start(&value[email_end + 1..]);
        let mut fields = tail.split(u8::is_ascii_whitespace);
        let timestamp = fields
            .next()
            .ok_or_else(|| Error::CorruptObject("signature has no timestamp".to_owned()))?;
        let timezone = fields
            .find(|field| !field.is_empty())
            .ok_or_else(|| Error::CorruptObject("signature has no timezone".to_owned()))?;

        let timestamp = std::str::from_utf8(timestamp)
            .map_err(|_| Error::CorruptObject("signature timestamp is not ASCII".to_owned()))?
            .parse()
            .map_err(|_| Error::CorruptObject("signature timestamp is invalid".to_owned()))?;

        Ok(Self {
            name: BString::from(name),
            email: BString::from(&value[email_start + 1..email_end]),
            timestamp,
            timezone_offset_minutes: parse_timezone(timezone)?,
        })
    }

    /// Serialize a canonical author/committer header value.
    #[must_use]
    pub fn serialize(&self) -> Vec<u8> {
        let mut output = Vec::new();
        output.extend_from_slice(self.name.as_ref());
        output.extend_from_slice(b" <");
        output.extend_from_slice(self.email.as_ref());
        output.extend_from_slice(b"> ");
        output.extend_from_slice(self.timestamp.to_string().as_bytes());
        output.push(b' ');
        output.extend_from_slice(format_timezone(self.timezone_offset_minutes).as_bytes());
        output
    }
}

fn parse_timezone(value: &[u8]) -> Result<i16> {
    if value.len() != 5
        || !matches!(value[0], b'+' | b'-')
        || !value[1..].iter().all(u8::is_ascii_digit)
    {
        return Err(Error::CorruptObject(
            "signature timezone is invalid".to_owned(),
        ));
    }
    let hours = i16::from(value[1] - b'0') * 10 + i16::from(value[2] - b'0');
    let minutes = i16::from(value[3] - b'0') * 10 + i16::from(value[4] - b'0');
    if hours > 23 || minutes > 59 {
        return Err(Error::CorruptObject(
            "signature timezone is out of range".to_owned(),
        ));
    }
    let offset = hours * 60 + minutes;
    Ok(if value[0] == b'-' { -offset } else { offset })
}

fn format_timezone(offset: i16) -> String {
    let sign = if offset < 0 { '-' } else { '+' };
    let absolute = offset.unsigned_abs();
    format!("{sign}{:02}{:02}", absolute / 60, absolute % 60)
}

fn trim_ascii_start(mut bytes: &[u8]) -> &[u8] {
    while bytes.first().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[1..];
    }
    bytes
}

fn trim_ascii_end(mut bytes: &[u8]) -> &[u8] {
    while bytes.last().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

/// A commit object with unknown headers retained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub tree: GitOid,
    pub parents: Vec<GitOid>,
    pub author: Signature,
    pub committer: Signature,
    pub extra_headers: Vec<(BString, BString)>,
    pub message: BString,
}

impl Commit {
    /// Parse canonical commit object data (without the loose-object header).
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptObject`] if required headers are missing or any header is invalid.
    pub fn parse(data: &[u8]) -> Result<Self> {
        let separator = data
            .windows(2)
            .position(|window| window == b"\n\n")
            .ok_or_else(|| Error::CorruptObject("commit has no message separator".to_owned()))?;
        let headers = parse_headers(&data[..separator])?;
        let message = BString::from(&data[separator + 2..]);

        let mut tree = None;
        let mut parents = Vec::new();
        let mut author = None;
        let mut committer = None;
        let mut extra_headers = Vec::new();

        for (name, value) in headers {
            let name_bytes: &[u8] = name.as_ref();
            match name_bytes {
                b"tree" => tree = Some(GitOid::from_hex(value.as_ref())?),
                b"parent" => parents.push(GitOid::from_hex(value.as_ref())?),
                b"author" => author = Some(Signature::parse(value.as_ref())?),
                b"committer" => committer = Some(Signature::parse(value.as_ref())?),
                _ => extra_headers.push((name, value)),
            }
        }

        Ok(Self {
            tree: tree.ok_or_else(|| Error::CorruptObject("commit has no tree".to_owned()))?,
            parents,
            author: author
                .ok_or_else(|| Error::CorruptObject("commit has no author".to_owned()))?,
            committer: committer
                .ok_or_else(|| Error::CorruptObject("commit has no committer".to_owned()))?,
            extra_headers,
            message,
        })
    }

    /// Serialize canonical commit object data.
    #[must_use]
    pub fn serialize(&self) -> Vec<u8> {
        let mut output = Vec::new();
        write_header(&mut output, b"tree", self.tree.to_hex().as_bytes());
        for parent in &self.parents {
            write_header(&mut output, b"parent", parent.to_hex().as_bytes());
        }
        write_header(&mut output, b"author", &self.author.serialize());
        write_header(&mut output, b"committer", &self.committer.serialize());
        for (name, value) in &self.extra_headers {
            write_header(&mut output, name.as_ref(), value.as_ref());
        }
        output.push(b'\n');
        output.extend_from_slice(self.message.as_ref());
        output
    }
}

/// An annotated Git tag object with optional `tagger` and unknown headers retained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub object: GitOid,
    pub object_kind: ObjectKind,
    pub name: BString,
    pub tagger: Option<Signature>,
    pub extra_headers: Vec<(BString, BString)>,
    pub message: BString,
}

impl Tag {
    /// Parse canonical tag object data (without the loose-object header).
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptObject`] if required headers are missing or any header is invalid.
    pub fn parse(data: &[u8]) -> Result<Self> {
        let (header_bytes, message) =
            if let Some(separator) = data.windows(2).position(|window| window == b"\n\n") {
                (&data[..separator], BString::from(&data[separator + 2..]))
            } else if let Some(stripped) = data.strip_suffix(b"\n") {
                (stripped, BString::default())
            } else {
                return Err(Error::CorruptObject(
                    "tag has no message separator".to_owned(),
                ));
            };
        let headers = parse_headers(header_bytes)?;

        let mut object = None;
        let mut object_kind = None;
        let mut name = None;
        let mut tagger = None;
        let mut extra_headers = Vec::new();

        for (header_name, value) in headers {
            let name_bytes: &[u8] = header_name.as_ref();
            match name_bytes {
                b"object" => object = Some(GitOid::from_hex(value.as_ref())?),
                b"type" => object_kind = Some(ObjectKind::from_bytes(value.as_ref())?),
                b"tag" => name = Some(value),
                b"tagger" => tagger = Some(Signature::parse(value.as_ref())?),
                _ => extra_headers.push((header_name, value)),
            }
        }

        Ok(Self {
            object: object.ok_or_else(|| Error::CorruptObject("tag has no object".to_owned()))?,
            object_kind: object_kind
                .ok_or_else(|| Error::CorruptObject("tag has no type".to_owned()))?,
            name: name.ok_or_else(|| Error::CorruptObject("tag has no tag name".to_owned()))?,
            tagger,
            extra_headers,
            message,
        })
    }

    /// Serialize canonical tag object data.
    #[must_use]
    pub fn serialize(&self) -> Vec<u8> {
        let mut output = Vec::new();
        write_header(&mut output, b"object", self.object.to_hex().as_bytes());
        write_header(&mut output, b"type", self.object_kind.as_bytes());
        write_header(&mut output, b"tag", self.name.as_ref());
        if let Some(tagger) = &self.tagger {
            write_header(&mut output, b"tagger", &tagger.serialize());
        }
        for (name, value) in &self.extra_headers {
            write_header(&mut output, name.as_ref(), value.as_ref());
        }
        output.push(b'\n');
        output.extend_from_slice(self.message.as_ref());
        output
    }
}

fn parse_headers(data: &[u8]) -> Result<Vec<(BString, BString)>> {
    let mut headers: Vec<(BString, BString)> = Vec::new();
    for line in data.split(|byte| *byte == b'\n') {
        if let Some(continuation) = line.strip_prefix(b" ") {
            let (_, value) = headers
                .last_mut()
                .ok_or_else(|| Error::CorruptObject("orphaned header continuation".to_owned()))?;
            value.push(b'\n');
            value.extend_from_slice(continuation);
            continue;
        }
        let space = line
            .iter()
            .position(|byte| *byte == b' ')
            .ok_or_else(|| Error::CorruptObject("commit header has no value".to_owned()))?;
        headers.push((
            BString::from(&line[..space]),
            BString::from(&line[space + 1..]),
        ));
    }
    Ok(headers)
}

fn write_header(output: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    output.extend_from_slice(name);
    output.push(b' ');
    let mut lines = value.split(|byte| *byte == b'\n');
    if let Some(first) = lines.next() {
        output.extend_from_slice(first);
    }
    for continuation in lines {
        output.extend_from_slice(b"\n ");
        output.extend_from_slice(continuation);
    }
    output.push(b'\n');
}

/// A mode stored in a tree entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeMode {
    File,
    Executable,
    Symlink,
    Directory,
    Gitlink,
}

impl TreeMode {
    #[must_use]
    pub const fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::File => b"100644",
            Self::Executable => b"100755",
            Self::Symlink => b"120000",
            Self::Directory => b"40000",
            Self::Gitlink => b"160000",
        }
    }

    pub(crate) fn from_bytes(value: &[u8]) -> Result<Self> {
        match value {
            b"100644" => Ok(Self::File),
            b"100755" => Ok(Self::Executable),
            b"120000" => Ok(Self::Symlink),
            b"40000" | b"040000" => Ok(Self::Directory),
            b"160000" => Ok(Self::Gitlink),
            _ => Err(Error::CorruptObject(format!(
                "unsupported tree mode {:?}",
                BString::from(value)
            ))),
        }
    }
}

/// One byte-safe tree entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: TreeMode,
    pub name: BString,
    pub oid: GitOid,
}

/// A Git directory snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    pub entries: Vec<TreeEntry>,
}

impl Tree {
    /// Parse binary tree object data using SHA-1 object ids.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptObject`] if an entry has an invalid mode, name, or object ID.
    pub fn parse(data: &[u8]) -> Result<Self> {
        Self::parse_in(data, ObjectFormat::Sha1)
    }

    /// Parse binary tree object data using the repository's object format.
    ///
    /// Tree entries carry raw ids, so their length must come from the repository format rather
    /// than being inferred from the surrounding bytes.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptObject`] if an entry has an invalid mode, name, or object ID.
    pub fn parse_in(mut data: &[u8], format: ObjectFormat) -> Result<Self> {
        let raw_len = format.raw_len();
        let mut entries = Vec::new();
        while !data.is_empty() {
            let space = data
                .iter()
                .position(|byte| *byte == b' ')
                .ok_or_else(|| Error::CorruptObject("tree entry has no mode".to_owned()))?;
            let mode = TreeMode::from_bytes(&data[..space])?;
            data = &data[space + 1..];
            let nul = data
                .iter()
                .position(|byte| *byte == 0)
                .ok_or_else(|| Error::CorruptObject("tree entry has no NUL".to_owned()))?;
            let name = BString::from(&data[..nul]);
            data = &data[nul + 1..];
            if data.len() < raw_len {
                return Err(Error::CorruptObject(
                    "tree entry has a short object id".to_owned(),
                ));
            }
            let oid = GitOid::from_raw(&data[..raw_len], format)?;
            data = &data[raw_len..];
            entries.push(TreeEntry { mode, name, oid });
        }
        Ok(Self { entries })
    }

    /// Serialize binary tree object data, preserving entry order.
    #[must_use]
    pub fn serialize(&self) -> Vec<u8> {
        let mut output = Vec::new();
        for entry in &self.entries {
            output.extend_from_slice(entry.mode.as_bytes());
            output.push(b' ');
            output.extend_from_slice(entry.name.as_ref());
            output.push(0);
            output.extend_from_slice(entry.oid.as_slice());
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_the_empty_blob_like_git() {
        assert_eq!(
            hash_object(ObjectKind::Blob, b"").to_hex(),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
    }

    #[test]
    fn canonical_object_round_trips() {
        let object = RawObject {
            kind: ObjectKind::Blob,
            data: b"a\0b\n".to_vec(),
        };
        assert_eq!(
            parse_canonical_object(&object.canonical_bytes()).unwrap(),
            object
        );
    }

    #[test]
    fn commit_preserves_byte_messages_and_multiline_headers() {
        let source = concat!(
            "tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n",
            "author A <a@example.com> 1 +0230\n",
            "committer C <c@example.com> 2 -0430\n",
            "gpgsig first\n",
            " second\n",
            "\n"
        )
        .as_bytes()
        .iter()
        .copied()
        .chain([0xff, b'\n'])
        .collect::<Vec<_>>();
        let commit = Commit::parse(&source).unwrap();
        let message: &[u8] = commit.message.as_ref();
        assert_eq!(message, &[0xff, b'\n']);
        assert_eq!(commit.author.timezone_offset_minutes, 150);
        assert_eq!(commit.committer.timezone_offset_minutes, -270);
        assert_eq!(commit.serialize(), source);
    }

    #[test]
    fn tree_round_trips_non_utf8_and_gitlinks() {
        let tree = Tree {
            entries: vec![
                TreeEntry {
                    mode: TreeMode::File,
                    name: BString::from(vec![b'a', 0xff]),
                    oid: GitOid::from_bytes([1; SHA1_LEN]),
                },
                TreeEntry {
                    mode: TreeMode::Gitlink,
                    name: BString::from("module"),
                    oid: GitOid::from_bytes([2; SHA1_LEN]),
                },
            ],
        };
        assert_eq!(Tree::parse(&tree.serialize()).unwrap(), tree);
    }

    #[test]
    fn tag_round_trips_tagger_optional_and_extra_headers() {
        let with_tagger = concat!(
            "object 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n",
            "type commit\n",
            "tag v1.0\n",
            "tagger T <t@example.com> 42 +0100\n",
            "gpgsig line1\n",
            " line2\n",
            "\n"
        )
        .as_bytes()
        .iter()
        .copied()
        .chain([b'm', b's', b'g', 0xff, b'\n'])
        .collect::<Vec<_>>();
        let parsed = Tag::parse(&with_tagger).unwrap();
        assert_eq!(parsed.object_kind, ObjectKind::Commit);
        assert_eq!(parsed.name, BString::from("v1.0"));
        assert!(parsed.tagger.is_some());
        assert_eq!(
            parsed.extra_headers,
            vec![(BString::from("gpgsig"), BString::from("line1\nline2"))]
        );
        assert_eq!(parsed.serialize(), with_tagger);

        let without_tagger = concat!(
            "object 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n",
            "type blob\n",
            "tag v0.1\n",
            "\n",
            "short tag\n"
        )
        .as_bytes();
        let parsed_no_tagger = Tag::parse(without_tagger).unwrap();
        assert!(parsed_no_tagger.tagger.is_none());
        assert_eq!(parsed_no_tagger.object_kind, ObjectKind::Blob);
        assert_eq!(parsed_no_tagger.serialize(), without_tagger);

        let missing_tag_header =
            b"object 4b825dc642cb6eb9a060e54bf8d69288fbee4904\ntype commit\n\nhi\n";
        assert!(matches!(
            Tag::parse(missing_tag_header),
            Err(Error::CorruptObject(_))
        ));
    }
}
