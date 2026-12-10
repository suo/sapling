/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::net::IpAddr;
use std::panic::RefUnwindSafe;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use anyhow::bail;
use http::HeaderName;
use http::HeaderValue;
use http::StatusCode;
use http::header::RETRY_AFTER;
use http::header::WWW_AUTHENTICATE;
use permission_checker::MononokeIdentitySet;
use thiserror::Error;
use tracing::error;
use tracing::warn;

use crate::ArcTokenAuthenticator;
use crate::AuthRejection;
use crate::Scheme;
use crate::credentials::token_from_authorization;
use crate::failed_logins::FailedLoginLimit;
use crate::failed_logins::FailedLogins;
use crate::sanitize;

/// Refused logins logged in each `LOG_WINDOW`. The rest are counted.
const MAX_LOGGED_REFUSALS: u32 = 20;
const LOG_WINDOW: Duration = Duration::from_secs(10);

/// Something token login depends on: `Err` says why no token can be
/// accepted for now.
type HealthCheck = Arc<dyn Fn() -> Result<(), String> + Send + Sync + RefUnwindSafe>;

/// Token login as a server applies it to requests: the authenticator, and
/// the challenge sent to requests it turns away.
#[derive(Clone)]
pub struct TokenAuth {
    authenticator: ArcTokenAuthenticator,
    realm: Arc<str>,
    health_checks: Vec<HealthCheck>,
    failed_logins: Option<Arc<FailedLogins>>,
    refusal_log: Arc<Mutex<RefusalLog>>,
}

/// Keeps refused logins, which anyone can cause, from flooding the log.
struct RefusalLog {
    window_start: Instant,
    logged: u32,
    suppressed: u32,
}

/// A request that token login turns away.
#[derive(Clone, Debug, Error)]
#[error("{message}")]
pub struct AuthFailure {
    status: StatusCode,
    message: String,
    challenges: Vec<HeaderValue>,
    retry_after: Option<Duration>,
}

impl AuthFailure {
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// Why the request was turned away, for the response body.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The `WWW-Authenticate` headers of the response.
    pub fn challenges(&self) -> &[HeaderValue] {
        &self.challenges
    }

    /// The headers of the response: the challenges, and when to retry.
    pub fn headers(&self) -> Vec<(HeaderName, HeaderValue)> {
        let mut headers: Vec<_> = self
            .challenges
            .iter()
            .map(|challenge| (WWW_AUTHENTICATE, challenge.clone()))
            .collect();
        if let Some(retry_after) = self.retry_after {
            headers.push((RETRY_AFTER, HeaderValue::from(retry_after.as_secs().max(1))));
        }
        headers
    }

    fn unavailable() -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "Token authentication is temporarily unavailable".to_string(),
            challenges: Vec::new(),
            retry_after: None,
        }
    }
}

impl TokenAuth {
    /// `realm` is sent in challenges, so is limited to printable ASCII
    /// without quotes or backslashes.
    pub fn new(authenticator: ArcTokenAuthenticator, realm: &str) -> Result<Self> {
        let printable = realm
            .chars()
            .all(|c| (c == ' ' || c.is_ascii_graphic()) && c != '"' && c != '\\');
        if realm.is_empty() || !printable {
            bail!(
                "Invalid authentication realm {realm:?}: use printable ASCII without quotes or backslashes"
            );
        }
        Ok(Self {
            authenticator,
            realm: realm.into(),
            health_checks: Vec::new(),
            failed_logins: None,
            refusal_log: Arc::new(Mutex::new(RefusalLog {
                window_start: Instant::now(),
                logged: 0,
                suppressed: 0,
            })),
        })
    }

    /// Refuses every token while `check` fails. For what a login is worth
    /// nothing without, such as the ACLs that say what it may do.
    pub fn with_health_check(
        mut self,
        check: impl Fn() -> Result<(), String> + Send + Sync + RefUnwindSafe + 'static,
    ) -> Self {
        self.health_checks.push(Arc::new(check));
        self
    }

    /// Turns away a source address that keeps failing to log in.
    pub fn with_failed_login_limit(mut self, limit: FailedLoginLimit) -> Self {
        self.failed_logins = Some(Arc::new(FailedLogins::new(limit)));
        self
    }

    /// Whether tokens can be accepted. They cannot once what token login
    /// depends on, such as the token file, has been failing to load for
    /// too long: the tokens and ACLs in force may have been revoked.
    pub async fn health(&self) -> Result<(), AuthFailure> {
        let mut health = self.authenticator.health().await;
        for check in &self.health_checks {
            if health.is_ok() {
                health = check();
            }
        }
        health.map_err(|reason| {
            if let Some(suppressed) = self.may_log_refusal() {
                error!(
                    "Token login is refusing every token: {}{}",
                    sanitize::for_log(&reason),
                    suppressed
                );
            }
            AuthFailure::unavailable()
        })
    }

    /// The identities of the token in a request's `Authorization` headers:
    /// `None` if the request has no such header. `client` is the address
    /// the request came from, when failed logins are limited by it.
    pub async fn authenticate(
        &self,
        authorization: &[HeaderValue],
        client: Option<IpAddr>,
    ) -> Result<Option<MononokeIdentitySet>, AuthFailure> {
        if authorization.is_empty() {
            return Ok(None);
        }
        let failed_logins = self.failed_logins.as_deref().zip(client);
        if let Some((failed_logins, client)) = failed_logins
            && let Some(blocked_for) = failed_logins.blocked_for(client)
        {
            return Err(AuthFailure {
                status: StatusCode::TOO_MANY_REQUESTS,
                message: "Too many failed logins from this address".to_string(),
                challenges: Vec::new(),
                retry_after: Some(blocked_for),
            });
        }
        self.health().await?;
        let (scheme, reason) = match token_from_authorization(authorization) {
            Ok(Some(presented)) => match self.authenticator.authenticate(&presented.token).await {
                Ok(identities) => return Ok(Some(identities)),
                Err(AuthRejection::Unavailable(reason)) => {
                    if let Some(suppressed) = self.may_log_refusal() {
                        warn!(
                            "Could not check token: {}{}",
                            sanitize::for_log(&reason),
                            suppressed
                        );
                    }
                    return Err(AuthFailure::unavailable());
                }
                Err(AuthRejection::Invalid(reason)) => (Some(presented.scheme), reason),
            },
            Ok(None) => return Ok(None),
            Err(e) => {
                let failure = self.unauthorized(e.scheme, e.reason);
                self.refused(client, e.reason);
                return Err(failure);
            }
        };
        self.refused(client, &reason);
        Err(self.unauthorized(scheme, "invalid or expired token"))
    }

    /// Counts and logs a login that was refused for `reason`.
    fn refused(&self, client: Option<IpAddr>, reason: &str) {
        let source = client.map_or_else(|| "unknown address".to_string(), |addr| addr.to_string());
        if let Some(suppressed) = self.may_log_refusal() {
            warn!(
                "Refused login from {}: {}{}",
                source,
                sanitize::for_log(reason),
                suppressed
            );
        }
        if let Some((failed_logins, client)) = self.failed_logins.as_deref().zip(client)
            && failed_logins.record(client)
        {
            warn!(
                "Too many failed logins from {}: its logins are refused for a while",
                source
            );
        }
    }

    /// Whether a refusal may be logged now. The text to append says how
    /// many were not logged since the last one that was.
    fn may_log_refusal(&self) -> Option<String> {
        let mut log = self
            .refusal_log
            .lock()
            .expect("should not be poisoned: nothing panics while holding it");
        let mut suppressed = String::new();
        if log.window_start.elapsed() >= LOG_WINDOW {
            if log.suppressed > 0 {
                suppressed = format!(" ({} more refusals were not logged)", log.suppressed);
            }
            *log = RefusalLog {
                window_start: Instant::now(),
                logged: 0,
                suppressed: 0,
            };
        }
        if log.logged >= MAX_LOGGED_REFUSALS {
            log.suppressed = log.suppressed.saturating_add(1);
            return None;
        }
        log.logged += 1;
        Some(suppressed)
    }

    /// The failure for a request that must authenticate and sent no
    /// credentials.
    pub fn missing_credentials(&self) -> AuthFailure {
        self.unauthorized(None, "credentials required")
    }

    fn unauthorized(&self, scheme: Option<Scheme>, reason: &str) -> AuthFailure {
        // Stock git and git-lfs only ask a credential helper after a Basic
        // challenge, so it is always offered.
        let mut challenges = vec![challenge(format!(
            "Basic realm=\"{}\", charset=\"UTF-8\"",
            self.realm
        ))];
        if scheme == Some(Scheme::Bearer) {
            challenges.push(challenge(format!(
                "Bearer realm=\"{}\", error=\"invalid_token\"",
                self.realm
            )));
        }
        AuthFailure {
            status: StatusCode::UNAUTHORIZED,
            message: format!("Authentication failed: {reason}"),
            challenges,
            retry_after: None,
        }
    }
}

fn challenge(challenge: String) -> HeaderValue {
    HeaderValue::from_str(&challenge).expect("the realm was checked to be a valid header value")
}

#[cfg(test)]
mod test {
    use async_trait::async_trait;
    use mononoke_macros::mononoke;
    use permission_checker::MononokeIdentity;

    use super::*;
    use crate::TokenAuthenticator;

    struct OneToken;

    #[async_trait]
    impl TokenAuthenticator for OneToken {
        async fn authenticate(&self, token: &str) -> Result<MononokeIdentitySet, AuthRejection> {
            match token {
                "good" => Ok([MononokeIdentity::from_legacy_type_data("USER", "alice")]
                    .into_iter()
                    .collect()),
                "down" => Err(AuthRejection::Unavailable("keys".to_string())),
                _ => Err(AuthRejection::Invalid("unknown token".to_string())),
            }
        }
    }

    const CLIENT: Option<IpAddr> = Some(IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1)));
    const OTHER_CLIENT: Option<IpAddr> = Some(IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 2)));

    fn token_auth() -> TokenAuth {
        TokenAuth::new(Arc::new(OneToken), "Mononoke").expect("valid realm")
    }

    fn header(value: &str) -> Vec<HeaderValue> {
        vec![HeaderValue::from_str(value).expect("valid header value")]
    }

    fn challenges(failure: &AuthFailure) -> Vec<&str> {
        failure
            .challenges()
            .iter()
            .map(|value| value.to_str().expect("ASCII"))
            .collect()
    }

    const BASIC_CHALLENGE: &str = "Basic realm=\"Mononoke\", charset=\"UTF-8\"";
    const BEARER_CHALLENGE: &str = "Bearer realm=\"Mononoke\", error=\"invalid_token\"";

    #[mononoke::test]
    async fn no_credentials_is_not_a_failure() {
        assert!(matches!(
            token_auth().authenticate(&[], CLIENT).await,
            Ok(None)
        ));
    }

    #[mononoke::test]
    async fn valid_token_yields_its_identities() {
        // "alice:good" and ":good"
        for value in ["Bearer good", "Basic YWxpY2U6Z29vZA==", "Basic Omdvb2Q="] {
            let identities = token_auth()
                .authenticate(&header(value), CLIENT)
                .await
                .expect("accepted")
                .expect("authenticated");
            let identities: Vec<String> = identities.iter().map(ToString::to_string).collect();
            assert_eq!(identities, vec!["USER:alice"], "{value}");
        }
    }

    #[mononoke::test]
    async fn invalid_bearer_token_is_challenged_for_both_schemes() {
        let failure = token_auth()
            .authenticate(&header("Bearer bad"), CLIENT)
            .await
            .expect_err("rejected");
        assert_eq!(failure.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            challenges(&failure),
            vec![BASIC_CHALLENGE, BEARER_CHALLENGE]
        );
        assert!(
            !failure.message().contains("unknown token"),
            "the authenticator's reason stays in the server log"
        );
    }

    #[mononoke::test]
    async fn invalid_basic_token_is_challenged_for_basic() {
        // "alice:bad"
        let failure = token_auth()
            .authenticate(&header("Basic YWxpY2U6YmFk"), CLIENT)
            .await
            .expect_err("rejected");
        assert_eq!(failure.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(challenges(&failure), vec![BASIC_CHALLENGE]);
    }

    #[mononoke::test]
    async fn malformed_credentials_are_challenged() {
        for value in ["Negotiate abc", "Basic !!!", "Bearer"] {
            let failure = token_auth()
                .authenticate(&header(value), CLIENT)
                .await
                .expect_err("rejected");
            assert_eq!(failure.status(), StatusCode::UNAUTHORIZED, "{value}");
            assert_eq!(challenges(&failure)[0], BASIC_CHALLENGE, "{value}");
        }
    }

    #[mononoke::test]
    async fn missing_credentials_are_challenged_for_basic() {
        let failure = token_auth().missing_credentials();
        assert_eq!(failure.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(challenges(&failure), vec![BASIC_CHALLENGE]);
    }

    #[mononoke::test]
    async fn unavailable_authenticator_is_not_a_challenge() {
        let failure = token_auth()
            .authenticate(&header("Bearer down"), CLIENT)
            .await
            .expect_err("rejected");
        assert_eq!(failure.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(failure.challenges().is_empty());
    }

    #[mononoke::test]
    async fn token_in_the_user_name_is_refused() {
        // "good:"
        let failure = token_auth()
            .authenticate(&header("Basic Z29vZDo="), CLIENT)
            .await
            .expect_err("rejected");
        assert_eq!(failure.status(), StatusCode::UNAUTHORIZED);
    }

    #[mononoke::test]
    async fn failing_health_check_refuses_every_token() {
        let healthy = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let token_auth = token_auth().with_health_check({
            let healthy = healthy.clone();
            move || match healthy.load(std::sync::atomic::Ordering::Relaxed) {
                true => Ok(()),
                false => Err("ACLs are stale".to_string()),
            }
        });
        assert!(token_auth.health().await.is_ok());
        assert!(
            token_auth
                .authenticate(&header("Bearer good"), CLIENT)
                .await
                .is_ok()
        );

        healthy.store(false, std::sync::atomic::Ordering::Relaxed);
        let failure = token_auth.health().await.expect_err("unhealthy");
        assert_eq!(failure.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!failure.message().contains("ACLs"), "{}", failure.message());
        let failure = token_auth
            .authenticate(&header("Bearer good"), CLIENT)
            .await
            .expect_err("refused");
        assert_eq!(failure.status(), StatusCode::SERVICE_UNAVAILABLE);
        // A request without credentials is still asked for them.
        assert!(matches!(
            token_auth.authenticate(&[], CLIENT).await,
            Ok(None)
        ));
    }

    #[mononoke::test]
    async fn failed_logins_block_their_source_address() {
        let token_auth = token_auth().with_failed_login_limit(FailedLoginLimit {
            max_failures: 3,
            window: Duration::from_secs(60),
        });
        for value in ["Bearer bad", "Basic !!!", "Bearer worse"] {
            let failure = token_auth
                .authenticate(&header(value), CLIENT)
                .await
                .expect_err("rejected");
            assert_eq!(failure.status(), StatusCode::UNAUTHORIZED, "{value}");
        }

        // Even a valid token is now turned away, without being looked at.
        let failure = token_auth
            .authenticate(&header("Bearer good"), CLIENT)
            .await
            .expect_err("blocked");
        assert_eq!(failure.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(failure.challenges().is_empty());
        let headers = failure.headers();
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].0, RETRY_AFTER);
        let retry_after: u64 = headers[0]
            .1
            .to_str()
            .expect("ASCII")
            .parse()
            .expect("seconds");
        assert!((1..=60).contains(&retry_after), "{retry_after}");

        // Other addresses are not affected, nor are requests that have yet
        // to send credentials.
        assert!(
            token_auth
                .authenticate(&header("Bearer good"), OTHER_CLIENT)
                .await
                .is_ok()
        );
        assert!(matches!(
            token_auth.authenticate(&[], CLIENT).await,
            Ok(None)
        ));
        // Without an address there is nothing to count by.
        for _ in 0..5 {
            let failure = token_auth
                .authenticate(&header("Bearer bad"), None)
                .await
                .expect_err("rejected");
            assert_eq!(failure.status(), StatusCode::UNAUTHORIZED);
        }
    }

    #[mononoke::test]
    async fn valid_logins_and_missing_credentials_are_not_counted() {
        let token_auth = token_auth().with_failed_login_limit(FailedLoginLimit {
            max_failures: 2,
            window: Duration::from_secs(60),
        });
        for _ in 0..10 {
            assert!(matches!(
                token_auth.authenticate(&[], CLIENT).await,
                Ok(None)
            ));
            assert!(
                token_auth
                    .authenticate(&header("Bearer good"), CLIENT)
                    .await
                    .is_ok()
            );
            // A token that could not be checked is not a failed login.
            let failure = token_auth
                .authenticate(&header("Bearer down"), CLIENT)
                .await
                .expect_err("unavailable");
            assert_eq!(failure.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
    }

    #[mononoke::test]
    fn refusals_are_logged_up_to_a_limit() {
        let token_auth = token_auth();
        for _ in 0..MAX_LOGGED_REFUSALS {
            assert_eq!(token_auth.may_log_refusal(), Some(String::new()));
        }
        assert_eq!(token_auth.may_log_refusal(), None);
        assert_eq!(token_auth.may_log_refusal(), None);
        // The next window says what the last one left out.
        token_auth
            .refusal_log
            .lock()
            .expect("not poisoned")
            .window_start -= LOG_WINDOW;
        assert_eq!(
            token_auth.may_log_refusal(),
            Some(" (2 more refusals were not logged)".to_string())
        );
    }

    #[mononoke::test]
    fn realm_must_be_safe_in_a_header() {
        for realm in ["", "a\"b", "a\\b", "a\nb", "caf\u{e9}"] {
            assert!(
                TokenAuth::new(Arc::new(OneToken), realm).is_err(),
                "{realm:?}"
            );
        }
        assert!(TokenAuth::new(Arc::new(OneToken), "My Server 1").is_ok());
    }
}
