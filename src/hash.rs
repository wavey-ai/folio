//! Stable hashes for leaf rows.
//!
//! Every hash is a truncated SHA-256 digest. SHA-256 gives identical results in
//! Rust (native and Wasm), in browsers (WebCrypto) and in PostgreSQL, where
//! `sha256()` is built in from version 11. See `docs/hashing.md`.

use sha2::{Digest, Sha256};

const PATH_TAG: &[u8] = b"folio:path:v1";
const RECORD_TAG: &[u8] = b"folio:rec:v1";

/// A 128-bit record key.
pub type RecordKey = [u8; 16];

/// The first 8 bytes of SHA-256 of `bytes`, read as a big-endian signed integer.
///
/// For text, this equals `folio_h64(text)` in the generated SQL.
#[must_use]
pub fn h64(bytes: &[u8]) -> i64 {
    let digest = Sha256::digest(bytes);
    let mut prefix = [0; 8];
    prefix.copy_from_slice(&digest[..8]);
    i64::from_be_bytes(prefix)
}

/// The hash of a value's exact text, as stored in `nodes.value`.
#[must_use]
pub fn value_hash(text: &str) -> i64 {
    h64(text.as_bytes())
}

/// Canonicalizes a scalar value for tolerant cross-format joins (`"000731"`, `"731"`, `"731.0"`,
/// `" US "` -> `"us"`). Matches `folio_norm_text(TEXT)` in PostgreSQL output.
#[must_use]
pub fn normalize_value(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(canonical_num) = canonicalize_simple_number(trimmed) {
        return canonical_num;
    }
    trimmed.to_lowercase()
}

/// Hash of [`normalize_value`], matching `folio_norm_h64(TEXT)` in PostgreSQL output.
#[must_use]
pub fn norm_value_hash(text: &str) -> i64 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return h64(b"");
    }
    if let Some(canonical_num) = canonicalize_simple_number(trimmed) {
        return h64(canonical_num.as_bytes());
    }
    // Fast path for already-lowercase ASCII (no heap allocation).
    if trimmed.bytes().all(|b| !b.is_ascii_uppercase() && b < 0x80) {
        return h64(trimmed.as_bytes());
    }
    h64(trimmed.to_lowercase().as_bytes())
}

fn canonicalize_simple_number(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut neg = false;
    if bytes.first() == Some(&b'-') {
        neg = true;
        i = 1;
    } else if bytes.first() == Some(&b'+') {
        i = 1;
    }
    let rest = &s[i..];
    if rest.is_empty() {
        return None;
    }
    let (int_part, frac_part) = match rest.split_once('.') {
        Some((int_p, frac_p)) => (int_p, Some(frac_p)),
        None => (rest, None),
    };
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if let Some(frac) = frac_part
        && (frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let int_trimmed = int_part.trim_start_matches('0');
    let int_norm = if int_trimmed.is_empty() {
        "0"
    } else {
        int_trimmed
    };
    let frac_norm = frac_part
        .map(|f| f.trim_end_matches('0'))
        .filter(|f| !f.is_empty());
    let is_zero = int_norm == "0" && frac_norm.is_none();
    let mut out = String::with_capacity(s.len());
    if neg && !is_zero {
        out.push('-');
    }
    out.push_str(int_norm);
    if let Some(frac) = frac_norm {
        out.push('.');
        out.push_str(frac);
    }
    Some(out)
}

/// One step of a path, kept in its original spelling.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Part {
    /// The source name of a root record.
    Source(String),
    /// An object key, or an XML field path.
    Key(String),
    /// A step into the items of an array.
    Items,
    /// A field promoted to its own table by `table_names`.
    Table,
    /// A field moved by a column override.
    Override(String),
    /// A scalar array item, stored under the path `value`.
    ScalarItem,
    /// The structural `_tree` row of a record.
    Tree,
}

impl Part {
    fn write(&self, digest: &mut Sha256) {
        match self {
            Self::Source(text) => write_text(digest, 1, text),
            Self::Key(text) => write_text(digest, 2, text),
            Self::Items => digest.update([3]),
            Self::Table => digest.update([4]),
            Self::Override(text) => write_text(digest, 5, text),
            Self::ScalarItem => digest.update([6]),
            Self::Tree => digest.update([7]),
        }
    }
}

fn write_text(digest: &mut Sha256, kind: u8, text: &str) {
    let length = u32::try_from(text.len()).unwrap_or(u32::MAX);
    digest.update([kind]);
    digest.update(length.to_be_bytes());
    digest.update(text.as_bytes());
}

/// The hash of a field: its record type path followed by its path inside the record.
pub(crate) fn path_hash(record_type: &[Part], field: &[Part]) -> i64 {
    let mut digest = Sha256::new();
    digest.update(PATH_TAG);
    for part in record_type {
        part.write(&mut digest);
    }
    digest.update([0]);
    for part in field {
        part.write(&mut digest);
    }
    let digest = digest.finalize();
    let mut prefix = [0; 8];
    prefix.copy_from_slice(&digest[..8]);
    i64::from_be_bytes(prefix)
}

/// The key of a record, derived from its parent's key and the steps that lead to it.
pub(crate) fn record_key(
    parent: Option<&RecordKey>,
    steps: &[Part],
    index: Option<u64>,
) -> RecordKey {
    let mut digest = Sha256::new();
    digest.update(RECORD_TAG);
    match parent {
        Some(parent) => {
            digest.update([1]);
            digest.update(parent);
        }
        None => digest.update([0]),
    }
    for step in steps {
        step.write(&mut digest);
    }
    if let Some(index) = index {
        digest.update([8]);
        digest.update(index.to_be_bytes());
    }
    let digest = digest.finalize();
    let mut key = [0; 16];
    key.copy_from_slice(&digest[..16]);
    key
}

/// Formats a record key into a stack-allocated 32-byte lowercase hex ASCII buffer.
pub(crate) fn key_hex_bytes(key: &RecordKey) -> [u8; 32] {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut buf = [0u8; 32];
    for (i, byte) in key.iter().enumerate() {
        buf[i * 2] = DIGITS[usize::from(byte >> 4)];
        buf[i * 2 + 1] = DIGITS[usize::from(byte & 0x0f)];
    }
    buf
}

/// Deterministic 8-byte signed surrogate record id derived from the first 8 bytes of a 128-bit
/// record key (either raw bytes or 32-char hex string). Halves index key width vs 16-byte UUID.
#[must_use]
pub fn record_rid_from_hex(key_hex: &str) -> i64 {
    let bytes = key_hex.as_bytes();
    if bytes.len() < 16 {
        return h64(bytes);
    }
    let mut out = 0u64;
    for i in 0..16 {
        let nibble = match bytes[i] {
            b'0'..=b'9' => u64::from(bytes[i] - b'0'),
            b'a'..=b'f' => u64::from(bytes[i] - b'a' + 10),
            b'A'..=b'F' => u64::from(bytes[i] - b'A' + 10),
            _ => return h64(bytes),
        };
        out = (out << 4) | nibble;
    }
    out as i64
}

/// A record key as 32 lowercase hex digits, which PostgreSQL accepts as a `uuid`.
pub(crate) fn key_hex(key: &RecordKey) -> String {
    let buf = key_hex_bytes(key);
    // SAFETY: `key_hex_bytes` writes only ASCII hex digits.
    String::from_utf8(buf.to_vec()).expect("hex bytes are valid UTF-8")
}

/// Serializes an `i64` as a decimal string, so JavaScript readers keep every digit.
pub(crate) mod i64_string {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    #[allow(clippy::trivially_copy_pass_by_ref)]
    pub(crate) fn serialize<S: Serializer>(value: &i64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_postgres_folio_h64() {
        // Computed in PostgreSQL 18 with the `folio_h64` definition in sql.rs.
        assert_eq!(value_hash("Smith & Sons Ltd"), 5_301_750_890_647_567_476);
        assert_eq!(value_hash("café"), -8_858_723_660_289_998_967);
        assert_eq!(value_hash("000731"), 2_184_166_409_188_743_760);
        assert_eq!(value_hash("731"), -986_540_773_525_597_110);
        assert_eq!(value_hash("731.0"), 7_249_036_988_491_400_777);
    }

    #[test]
    fn separates_key_spellings_and_nesting() {
        let root = [Part::Source("report".to_owned())];
        let flat = path_hash(&root, &[Part::Key("Property__c".to_owned())]);
        let nested = path_hash(
            &root,
            &[Part::Key("Property".to_owned()), Part::Key("c".to_owned())],
        );
        let camel = path_hash(&root, &[Part::Key("postCode".to_owned())]);
        let snake = path_hash(&root, &[Part::Key("post_code".to_owned())]);
        let item = path_hash(&root, &[Part::ScalarItem]);
        let value = path_hash(&root, &[Part::Key("value".to_owned())]);

        assert_ne!(flat, nested);
        assert_ne!(camel, snake);
        assert_ne!(item, value);
    }

    #[test]
    fn formats_keys_as_uuid_hex() {
        let key = record_key(None, &[Part::Source("report".to_owned())], None);
        let hex = key_hex(&key);
        assert_eq!(hex.len(), 32);
        assert!(hex.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
}
