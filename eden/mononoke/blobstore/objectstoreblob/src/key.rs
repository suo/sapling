/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Mapping between blobstore keys and object names.
//!
//! Bytes in `[A-Za-z0-9._-]` are kept; every other byte is written as `%XX`
//! with upper-case hex digits. The keys `.` and `..` are written as `%2E` and
//! `%2E%2E` so that no name is a relative path segment. The mapping is
//! one-to-one, and names never contain `/`.
//!
//! Names beginning with `%check.` belong to no key: the blobstore uses them
//! for the scratch objects of its start-up check.

use std::fmt::Write;
use std::hash::BuildHasher;
use std::hash::RandomState;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

/// Prefix of scratch object names. `%c` is not an escape, so no key encodes
/// to a name that starts like this.
pub(crate) const SCRATCH_PREFIX: &str = "%check.";

/// A scratch object name that no other process or call will pick.
pub(crate) fn scratch_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since_epoch| since_epoch.as_nanos());
    let random = RandomState::new().hash_one(nanos);
    format!(
        "{SCRATCH_PREFIX}{}.{nanos}.{random:016x}",
        std::process::id()
    )
}

fn is_plain(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
}

/// Encode each byte on its own. The encoding of a prefix of a key is a prefix
/// of the encoding of the key, except for the keys `.` and `..`.
pub(crate) fn encode_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
        if is_plain(byte) {
            out.push(byte as char);
        } else {
            write!(out, "%{byte:02X}").expect("writing to a String cannot fail");
        }
    }
    out
}

/// Inverse of [`encode_bytes`]. `None` unless `name` is exactly what
/// `encode_bytes` produces for some byte string.
pub(crate) fn decode_bytes(name: &str) -> Option<Vec<u8>> {
    fn hex(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }

    let bytes = name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte == b'%' {
            let decoded = hex(*bytes.get(i + 1)?)? * 16 + hex(*bytes.get(i + 2)?)?;
            if is_plain(decoded) {
                // Plain bytes are never escaped.
                return None;
            }
            out.push(decoded);
            i += 3;
        } else if is_plain(byte) {
            out.push(byte);
            i += 1;
        } else {
            return None;
        }
    }
    Some(out)
}

/// The object name for `key`.
pub fn encode_key(key: &str) -> String {
    match key {
        "." => "%2E".to_string(),
        ".." => "%2E%2E".to_string(),
        key => encode_bytes(key.as_bytes()),
    }
}

/// The key stored under object name `name`, or `None` if `name` was not
/// produced by [`encode_key`].
pub fn decode_key(name: &str) -> Option<String> {
    match name {
        "." | ".." => None,
        "%2E" => Some(".".to_string()),
        "%2E%2E" => Some("..".to_string()),
        name => String::from_utf8(decode_bytes(name)?).ok(),
    }
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;

    #[mononoke::test]
    fn scratch_names_belong_to_no_key() {
        let (one, two) = (scratch_name(), scratch_name());
        assert_ne!(one, two);
        for name in [one.as_str(), two.as_str(), SCRATCH_PREFIX] {
            assert!(name.starts_with(SCRATCH_PREFIX));
            assert_eq!(decode_key(name), None, "{name}");
            assert!(!name.contains('/'));
        }
        // A key that looks like a scratch name is stored under another name.
        assert_ne!(encode_key(&one), one);
        assert_eq!(decode_key(&encode_key(&one)), Some(one));
    }

    #[mononoke::test]
    fn plain_keys_are_unchanged() {
        for key in [
            "repo0000.content.blake2.0123456789abcdef",
            "repo0000.alias.sha256.ABCDEF",
            "eph17.repo0000.derived_root-fsnode.v2_a-b.c",
            ".hidden",
            "trailing.",
            "...",
        ] {
            assert_eq!(encode_key(key), key);
            assert_eq!(decode_key(key).as_deref(), Some(key));
        }
    }

    #[mononoke::test]
    fn other_bytes_are_escaped() {
        assert_eq!(encode_key("a/b"), "a%2Fb");
        assert_eq!(encode_key("a b+c%d"), "a%20b%2Bc%25d");
        assert_eq!(encode_key("caf\u{e9}"), "caf%C3%A9");
        assert_eq!(encode_key("a\nb"), "a%0Ab");
        assert_eq!(encode_key("."), "%2E");
        assert_eq!(encode_key(".."), "%2E%2E");
    }

    #[mononoke::test]
    fn roundtrip() {
        let mut keys: Vec<String> = vec![
            ".".into(),
            "..".into(),
            "/".into(),
            "//".into(),
            "a//b/".into(),
            "%".into(),
            "%2E".into(),
            "%41".into(),
            " ".into(),
            "\u{1f600}".into(),
            "\u{10ffff}".into(),
            "x".repeat(200),
        ];
        keys.extend((0u8..=127).map(|b| format!("k{}k", b as char)));
        for key in keys {
            let name = encode_key(&key);
            assert!(
                name.bytes().all(|b| is_plain(b) || b == b'%'),
                "{name:?} has an unexpected byte"
            );
            assert!(name != "." && name != "..");
            assert_eq!(decode_key(&name), Some(key.clone()), "key {key:?}");
        }
    }

    #[mononoke::test]
    fn names_from_elsewhere_are_rejected() {
        for name in [
            "a/b",
            "a b",
            "%",
            "%2",
            "%2e",
            "%zz",
            "%41",
            "caf\u{e9}",
            ".",
            "..",
            "%FF",
        ] {
            assert_eq!(decode_key(name), None, "name {name:?}");
        }
    }

    #[mononoke::test]
    fn prefix_of_key_is_prefix_of_name() {
        let key = "eph12.repo/caf\u{e9}";
        let name = encode_key(key);
        for end in 0..=key.len() {
            let prefix = encode_bytes(&key.as_bytes()[..end]);
            assert!(name.starts_with(&prefix), "{prefix:?} vs {name:?}");
        }
    }
}
