/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Keeping credentials that clients put in a URL out of logs.

use std::borrow::Cow;

use http::Uri;

const REDACTED: &str = "REDACTED";

/// A query parameter is taken for a credential when its name contains one
/// of these, or is one of [`SECRET_NAMES`].
const SECRET_NAME_PARTS: &[&str] = &[
    "token",
    "secret",
    "passw",
    "signature",
    "credential",
    "auth",
    "session",
    "jwt",
    "apikey",
    "api_key",
    "api-key",
];

const SECRET_NAMES: &[&str] = &["key", "sig", "code", "pwd"];

fn is_secret(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    SECRET_NAMES.contains(&name.as_str())
        || SECRET_NAME_PARTS.iter().any(|part| name.contains(part))
}

/// `query` with the value of every parameter that looks like a credential
/// replaced. Parameter names and the other values are kept as they are.
pub fn redact_query(query: &str) -> Cow<'_, str> {
    let secret = |parameter: &str| {
        parameter
            .split_once('=')
            .is_some_and(|(name, value)| !value.is_empty() && is_secret(name))
    };
    if !query.split('&').any(secret) {
        return Cow::Borrowed(query);
    }
    let redacted: Vec<Cow<'_, str>> = query
        .split('&')
        .map(|parameter| match parameter.split_once('=') {
            Some((name, _)) if secret(parameter) => Cow::Owned(format!("{name}={REDACTED}")),
            _ => Cow::Borrowed(parameter),
        })
        .collect();
    Cow::Owned(redacted.join("&"))
}

/// `uri` as it is logged: its query goes through [`redact_query`].
pub fn redact_uri(uri: &Uri) -> String {
    match uri.query().map(redact_query) {
        Some(Cow::Owned(query)) => format!("{}?{}", uri.path(), query),
        _ => uri.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;

    #[mononoke::test]
    fn credentials_are_replaced_and_the_rest_is_kept() {
        for (query, expected) in [
            ("service=git-upload-pack", "service=git-upload-pack"),
            ("token=abc", "token=REDACTED"),
            ("a=1&access_token=abc&b=2", "a=1&access_token=REDACTED&b=2"),
            ("X-Amz-Signature=abc&x=1", "X-Amz-Signature=REDACTED&x=1"),
            ("Password=a%26b", "Password=REDACTED"),
            ("key=abc&keys=abc", "key=REDACTED&keys=abc"),
            ("code=abc&sig=abc", "code=REDACTED&sig=REDACTED"),
            ("token=a=b", "token=REDACTED"),
            ("token=&token", "token=&token"),
            ("", ""),
            ("&&", "&&"),
        ] {
            assert_eq!(redact_query(query), expected, "{query}");
        }
        assert!(matches!(redact_query("a=1&b=2"), Cow::Borrowed(_)));
    }

    #[mononoke::test]
    fn uris_keep_their_path() {
        let uri: Uri = "/repo/objects/batch?token=abc&x=1".parse().unwrap();
        assert_eq!(redact_uri(&uri), "/repo/objects/batch?token=REDACTED&x=1");
        let uri: Uri = "/repo/info/refs?service=git-upload-pack".parse().unwrap();
        assert_eq!(redact_uri(&uri), "/repo/info/refs?service=git-upload-pack");
        let uri: Uri = "/health_check".parse().unwrap();
        assert_eq!(redact_uri(&uri), "/health_check");
    }
}
