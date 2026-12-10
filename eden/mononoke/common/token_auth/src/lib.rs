/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Token login for Mononoke's HTTP servers: a token from a request's
//! `Authorization` header is exchanged for the identities it grants.

mod args;
mod credentials;
mod failed_logins;
mod oidc;
mod request;
mod sanitize;
mod token_file;

use std::panic::RefUnwindSafe;
use std::sync::Arc;

use async_trait::async_trait;
use permission_checker::MononokeIdentitySet;
use thiserror::Error;

pub use crate::args::ServerSetup;
pub use crate::args::TokenAuthArgs;
pub use crate::credentials::MalformedCredentials;
pub use crate::credentials::PresentedToken;
pub use crate::credentials::Scheme;
pub use crate::credentials::token_from_authorization;
pub use crate::failed_logins::FailedLoginLimit;
pub use crate::oidc::Algorithm;
pub use crate::oidc::IdentityMappingConfig;
pub use crate::oidc::IssuerConfig;
pub use crate::oidc::OidcAuthenticator;
pub use crate::oidc::OidcConfig;
pub use crate::request::AuthFailure;
pub use crate::request::TokenAuth;
pub use crate::token_file::DEFAULT_RELOAD_GRACE;
pub use crate::token_file::MintedToken;
pub use crate::token_file::TOKEN_PREFIX;
pub use crate::token_file::TokenEntry;
pub use crate::token_file::TokenFile;
pub use crate::token_file::TokenFileAuthenticator;
pub use crate::token_file::TokenFileSummary;
pub use crate::token_file::check_token_file;
pub use crate::token_file::hash_token;
pub use crate::token_file::mint_token;

/// Why a token was not exchanged for identities.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum AuthRejection {
    /// The token is not acceptable: unknown, expired or malformed.
    #[error("{0}")]
    Invalid(String),
    /// The token could not be checked, and may be valid.
    #[error("{0}")]
    Unavailable(String),
}

/// Exchanges a token for the identities it grants.
#[async_trait]
pub trait TokenAuthenticator: Send + Sync + RefUnwindSafe + 'static {
    async fn authenticate(&self, token: &str) -> Result<MononokeIdentitySet, AuthRejection>;

    /// `Err` says why no token can be accepted for now: what the
    /// authenticator checks tokens against may be out of date.
    async fn health(&self) -> Result<(), String> {
        Ok(())
    }
}

pub type ArcTokenAuthenticator = Arc<dyn TokenAuthenticator>;

/// Asks each authenticator in turn; the first to accept the token wins.
pub struct ChainAuthenticator {
    authenticators: Vec<ArcTokenAuthenticator>,
}

impl ChainAuthenticator {
    pub fn new(authenticators: Vec<ArcTokenAuthenticator>) -> Self {
        Self { authenticators }
    }
}

#[async_trait]
impl TokenAuthenticator for ChainAuthenticator {
    async fn authenticate(&self, token: &str) -> Result<MononokeIdentitySet, AuthRejection> {
        let mut invalid = Vec::new();
        let mut unavailable = Vec::new();
        for authenticator in &self.authenticators {
            match authenticator.authenticate(token).await {
                Ok(identities) => return Ok(identities),
                Err(AuthRejection::Invalid(reason)) => invalid.push(reason),
                Err(AuthRejection::Unavailable(reason)) => unavailable.push(reason),
            }
        }
        // A token one authenticator could not check may still be valid.
        if !unavailable.is_empty() {
            return Err(AuthRejection::Unavailable(unavailable.join("; ")));
        }
        if invalid.is_empty() {
            invalid.push("no authenticator is configured".to_string());
        }
        Err(AuthRejection::Invalid(invalid.join("; ")))
    }

    async fn health(&self) -> Result<(), String> {
        for authenticator in &self.authenticators {
            authenticator.health().await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use mononoke_macros::mononoke;
    use permission_checker::MononokeIdentity;

    use super::*;

    struct Fixed(Result<MononokeIdentitySet, AuthRejection>);

    #[async_trait]
    impl TokenAuthenticator for Fixed {
        async fn authenticate(&self, _token: &str) -> Result<MononokeIdentitySet, AuthRejection> {
            self.0.clone()
        }
    }

    fn user(name: &str) -> MononokeIdentitySet {
        [MononokeIdentity::from_legacy_type_data("USER", name)]
            .into_iter()
            .collect()
    }

    fn chain(results: Vec<Result<MononokeIdentitySet, AuthRejection>>) -> ChainAuthenticator {
        ChainAuthenticator::new(
            results
                .into_iter()
                .map(|result| Arc::new(Fixed(result)) as ArcTokenAuthenticator)
                .collect(),
        )
    }

    #[mononoke::test]
    async fn chain_takes_the_first_acceptance() {
        let chain = chain(vec![
            Err(AuthRejection::Invalid("unknown token".to_string())),
            Ok(user("alice")),
            Ok(user("bob")),
        ]);
        assert_eq!(chain.authenticate("t").await, Ok(user("alice")));
    }

    #[mononoke::test]
    async fn chain_reports_every_rejection() {
        let chain = chain(vec![
            Err(AuthRejection::Invalid("unknown token".to_string())),
            Err(AuthRejection::Invalid("not a JWT".to_string())),
        ]);
        assert_eq!(
            chain.authenticate("t").await,
            Err(AuthRejection::Invalid(
                "unknown token; not a JWT".to_string()
            ))
        );
    }

    #[mononoke::test]
    async fn chain_is_unavailable_if_any_authenticator_is() {
        let chain = chain(vec![
            Err(AuthRejection::Invalid("unknown token".to_string())),
            Err(AuthRejection::Unavailable("no signing keys".to_string())),
        ]);
        assert_eq!(
            chain.authenticate("t").await,
            Err(AuthRejection::Unavailable("no signing keys".to_string()))
        );
    }

    #[mononoke::test]
    async fn empty_chain_rejects() {
        assert!(matches!(
            chain(vec![]).authenticate("t").await,
            Err(AuthRejection::Invalid(_))
        ));
    }
}
