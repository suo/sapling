/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Bookkeeping for key enumeration: which object names to list for a key
//! range, and how to carry a position from one page to the next.

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;

use crate::key::decode_bytes;
use crate::key::encode_bytes;

const TOKEN_VERSION: &str = "v1";

/// An inclusive key range (an empty bound is open) and the object name the
/// previous page ended at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Enumeration {
    pub begin_key: String,
    pub end_key: String,
    pub after: Option<String>,
}

impl Enumeration {
    pub fn start(begin_key: &str, end_key: &str) -> Self {
        Self {
            begin_key: begin_key.to_string(),
            end_key: end_key.to_string(),
            after: None,
        }
    }

    pub fn contains(&self, key: &str) -> bool {
        (self.begin_key.is_empty() || key >= self.begin_key.as_str())
            && (self.end_key.is_empty() || key <= self.end_key.as_str())
    }

    /// Prefix shared by the names of all keys in the range. Listing this
    /// prefix is enough; `contains` still decides which keys are returned.
    pub fn name_prefix(&self) -> String {
        if self.begin_key.is_empty() || self.end_key.is_empty() {
            return String::new();
        }
        let begin = self.begin_key.as_bytes();
        let end = self.end_key.as_bytes();
        let len = begin.iter().zip(end).take_while(|(a, b)| a == b).count();
        let common = &begin[..len];
        // `.` and `..` are the only keys whose names do not start with the
        // encoding of their own prefixes.
        if common == b"." || common == b".." {
            return String::new();
        }
        encode_bytes(common)
    }

    /// The same range, continuing after object name `name`.
    pub fn continue_after(&self, name: &str) -> Self {
        Self {
            after: Some(name.to_string()),
            ..self.clone()
        }
    }

    pub fn to_token(&self) -> String {
        format!(
            "{TOKEN_VERSION}/{}/{}/{}",
            encode_bytes(self.begin_key.as_bytes()),
            encode_bytes(self.end_key.as_bytes()),
            encode_bytes(self.after.as_deref().unwrap_or_default().as_bytes()),
        )
    }

    pub fn from_token(token: &str) -> Result<Self> {
        let parts: Vec<&str> = token.split('/').collect();
        let [TOKEN_VERSION, begin_key, end_key, after] = parts.as_slice() else {
            bail!("unrecognised enumeration token {token:?}");
        };
        let field = |part: &str| -> Result<String> {
            let bytes = decode_bytes(part)
                .with_context(|| format!("malformed enumeration token {token:?}"))?;
            String::from_utf8(bytes)
                .with_context(|| format!("malformed enumeration token {token:?}"))
        };
        let after = field(after)?;
        Ok(Self {
            begin_key: field(begin_key)?,
            end_key: field(end_key)?,
            after: (!after.is_empty()).then_some(after),
        })
    }
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;
    use crate::key::encode_key;

    #[mononoke::test]
    fn range_is_inclusive_and_open_when_empty() {
        let all = Enumeration::start("", "");
        assert!(all.contains("anything"));
        let range = Enumeration::start("b", "d");
        assert!(!range.contains("a"));
        assert!(range.contains("b"));
        assert!(range.contains("c/x"));
        assert!(range.contains("d"));
        assert!(!range.contains("da"));
        let from = Enumeration::start("b", "");
        assert!(from.contains("zzz"));
        assert!(!from.contains("a"));
    }

    #[mononoke::test]
    fn name_prefix_covers_every_key_in_range() {
        for (begin, end, expected) in [
            ("", "", ""),
            ("abc", "", ""),
            ("", "abc", ""),
            ("eph12.", "eph12.\u{10ffff}", "eph12."),
            ("eph12.repo0000.x", "eph12.\u{10ffff}", "eph12."),
            ("a/b/c", "a/b/d", "a%2Fb%2F"),
            ("abc", "abd", "ab"),
            ("abc", "xyz", ""),
            (".", "..", ""),
            ("..", "..x", ""),
            ("..a", "..b", ""),
        ] {
            let range = Enumeration::start(begin, end);
            assert_eq!(range.name_prefix(), expected, "range {begin:?}..={end:?}");
        }

        let range = Enumeration::start(".", "..");
        for key in [".", ".."] {
            assert!(range.contains(key));
            assert!(encode_key(key).starts_with(&range.name_prefix()));
        }
        let range = Enumeration::start("eph12.", "eph12.\u{10ffff}");
        for key in ["eph12.", "eph12.repo/caf\u{e9}", "eph12.."] {
            assert!(range.contains(key));
            assert!(encode_key(key).starts_with(&range.name_prefix()));
        }
    }

    #[mononoke::test]
    fn token_roundtrip() {
        for state in [
            Enumeration::start("", ""),
            Enumeration::start("eph12.", "eph12.\u{10ffff}"),
            Enumeration::start("a/b", "a/c").continue_after("a%2Fb%2Fname"),
            Enumeration::start("", "").continue_after("repo0000.content.blake2.00ff"),
        ] {
            let token = state.to_token();
            assert_eq!(Enumeration::from_token(&token).unwrap(), state, "{token}");
        }
    }

    #[mononoke::test]
    fn foreign_tokens_are_rejected() {
        for token in [
            "",
            "v1",
            "v2/a/b/c",
            "v1/a/b",
            "v1/a b/c/d",
            "v1/%zz//",
            "x",
        ] {
            assert!(Enumeration::from_token(token).is_err(), "token {token:?}");
        }
    }
}
