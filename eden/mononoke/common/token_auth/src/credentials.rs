/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use http::HeaderValue;
use thiserror::Error;

/// The `Authorization` scheme a token arrived under.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scheme {
    Bearer,
    Basic,
}

/// A token taken from an `Authorization` header.
#[derive(Clone, Eq, PartialEq)]
pub struct PresentedToken {
    pub scheme: Scheme,
    pub token: String,
}

impl fmt::Debug for PresentedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PresentedToken")
            .field("scheme", &self.scheme)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// `Authorization` headers that do not carry a usable token.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[error("{reason}")]
pub struct MalformedCredentials {
    /// The scheme of the header, when it is one this server understands.
    pub scheme: Option<Scheme>,
    pub reason: &'static str,
}

fn malformed(scheme: Option<Scheme>, reason: &'static str) -> MalformedCredentials {
    MalformedCredentials { scheme, reason }
}

/// The token in a request's `Authorization` headers, or `None` if it has none.
///
/// `Bearer <token>` carries the token itself. `Basic` carries
/// `base64(user:password)`: the password is the token and the user name is
/// ignored. A token is never taken from the user name, which clients and
/// proxies treat as public: it is stored in URLs and written to logs.
pub fn token_from_authorization(
    authorization: &[HeaderValue],
) -> Result<Option<PresentedToken>, MalformedCredentials> {
    let value = match authorization {
        [] => return Ok(None),
        [value] => value,
        _ => return Err(malformed(None, "more than one Authorization header")),
    };
    let value = value
        .to_str()
        .map_err(|_| malformed(None, "Authorization header is not ASCII"))?
        .trim();
    let (scheme, rest) = match value.split_once(' ') {
        Some((scheme, rest)) => (scheme, rest.trim()),
        None => (value, ""),
    };
    if scheme.eq_ignore_ascii_case("bearer") {
        if rest.is_empty() || rest.contains(char::is_whitespace) {
            return Err(malformed(Some(Scheme::Bearer), "malformed Bearer token"));
        }
        Ok(Some(PresentedToken {
            scheme: Scheme::Bearer,
            token: rest.to_string(),
        }))
    } else if scheme.eq_ignore_ascii_case("basic") {
        let malformed_basic = || malformed(Some(Scheme::Basic), "malformed Basic credentials");
        let decoded = STANDARD.decode(rest).map_err(|_| malformed_basic())?;
        let decoded = String::from_utf8(decoded).map_err(|_| malformed_basic())?;
        let (_user, password) = decoded.split_once(':').ok_or_else(malformed_basic)?;
        if password.is_empty() {
            return Err(malformed(
                Some(Scheme::Basic),
                "Basic credentials have no password",
            ));
        }
        Ok(Some(PresentedToken {
            scheme: Scheme::Basic,
            token: password.to_string(),
        }))
    } else {
        Err(malformed(None, "unsupported Authorization scheme"))
    }
}

#[cfg(test)]
mod test {
    use mononoke_macros::mononoke;

    use super::*;

    fn parse(values: &[&str]) -> Result<Option<PresentedToken>, MalformedCredentials> {
        let values: Vec<HeaderValue> = values
            .iter()
            .map(|value| HeaderValue::from_str(value).expect("valid header value"))
            .collect();
        token_from_authorization(&values)
    }

    fn basic(userpass: &str) -> String {
        format!("Basic {}", STANDARD.encode(userpass))
    }

    fn token(scheme: Scheme, token: &str) -> Result<Option<PresentedToken>, MalformedCredentials> {
        Ok(Some(PresentedToken {
            scheme,
            token: token.to_string(),
        }))
    }

    #[mononoke::test]
    fn no_header_is_no_token() {
        assert_eq!(parse(&[]), Ok(None));
    }

    #[mononoke::test]
    fn bearer() {
        assert_eq!(parse(&["Bearer abc.def"]), token(Scheme::Bearer, "abc.def"));
        assert_eq!(parse(&["bearer abc"]), token(Scheme::Bearer, "abc"));
        assert_eq!(parse(&["BEARER   abc  "]), token(Scheme::Bearer, "abc"));
    }

    #[mononoke::test]
    fn basic_password_is_the_token() {
        assert_eq!(
            parse(&[&basic("alice:secret")]),
            token(Scheme::Basic, "secret")
        );
        assert_eq!(
            parse(&[&basic("ignored:with:colons")]),
            token(Scheme::Basic, "with:colons")
        );
        assert_eq!(parse(&[&basic(":secret")]), token(Scheme::Basic, "secret"));
        assert_eq!(
            parse(&[&basic("alice:secret").replace("Basic", "basic")]),
            token(Scheme::Basic, "secret")
        );
    }

    #[mononoke::test]
    fn basic_user_name_is_never_the_token() {
        let error = parse(&[&basic("secret:")]).expect_err("no password");
        assert_eq!(error.scheme, Some(Scheme::Basic));
        assert_eq!(error.reason, "Basic credentials have no password");
    }

    #[mononoke::test]
    fn malformed_credentials() {
        let scheme_of = |values: &[&str]| parse(values).expect_err("malformed").scheme;
        assert_eq!(scheme_of(&["Bearer"]), Some(Scheme::Bearer));
        assert_eq!(scheme_of(&["Bearer "]), Some(Scheme::Bearer));
        assert_eq!(scheme_of(&["Bearer a b"]), Some(Scheme::Bearer));
        assert_eq!(scheme_of(&["Basic"]), Some(Scheme::Basic));
        assert_eq!(scheme_of(&["Basic !!!"]), Some(Scheme::Basic));
        assert_eq!(scheme_of(&[&basic("no-colon")]), Some(Scheme::Basic));
        assert_eq!(scheme_of(&[&basic(":")]), Some(Scheme::Basic));
        assert_eq!(scheme_of(&["Negotiate abc"]), None);
        assert_eq!(scheme_of(&["abc"]), None);
        assert_eq!(scheme_of(&[""]), None);
        assert_eq!(scheme_of(&["Bearer a", "Bearer a"]), None);
    }

    #[mononoke::test]
    fn basic_that_is_not_utf8_is_malformed() {
        let value = format!("Basic {}", STANDARD.encode([0xff, b':', 0xfe]));
        assert!(parse(&[&value]).is_err());
    }

    #[mononoke::test]
    fn debug_does_not_print_the_token() {
        let presented = parse(&["Bearer hunter2"])
            .expect("well formed")
            .expect("a token");
        assert!(!format!("{presented:?}").contains("hunter2"));
    }
}
