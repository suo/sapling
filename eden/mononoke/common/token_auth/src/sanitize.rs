/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

/// The most characters of client-supplied text that go into one log line.
const MAX_LOGGED_CHARS: usize = 200;

/// Text that a client had a hand in, made safe to write to a log: it stays
/// on one line, whatever control characters it has, and is cut short.
pub(crate) fn for_log(text: &str) -> String {
    let mut logged = String::new();
    let mut chars = text.chars();
    for c in chars.by_ref().take(MAX_LOGGED_CHARS) {
        if c.is_control() {
            logged.extend(c.escape_default());
        } else {
            logged.push(c);
        }
    }
    if chars.next().is_some() {
        logged.push_str("...");
    }
    logged
}

#[cfg(test)]
mod test {
    use mononoke_macros::mononoke;

    use super::*;

    #[mononoke::test]
    fn control_characters_are_escaped() {
        assert_eq!(for_log("plain text: caf\u{e9}"), "plain text: caf\u{e9}");
        assert_eq!(
            for_log("one\ntwo\r\u{1b}[31m\u{0}"),
            "one\\ntwo\\r\\u{1b}[31m\\u{0}"
        );
    }

    #[mononoke::test]
    fn long_text_is_cut() {
        let logged = for_log(&"x".repeat(100_000));
        assert_eq!(logged.len(), MAX_LOGGED_CHARS + 3);
        assert!(logged.ends_with("..."));
        assert_eq!(
            for_log(&"x".repeat(MAX_LOGGED_CHARS)).len(),
            MAX_LOGGED_CHARS
        );
    }
}
