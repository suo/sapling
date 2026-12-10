/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::net::IpAddr;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use clap::Args;
use permission_checker::AclProvider;
use tracing::info;
use tracing::warn;

use crate::ArcTokenAuthenticator;
use crate::ChainAuthenticator;
use crate::FailedLoginLimit;
use crate::TokenAuth;
use crate::oidc::OidcAuthenticator;
use crate::token_file::TokenFileAuthenticator;

/// The shortest grace period: the ACL file is re-read every few seconds,
/// and one slow read must not refuse every token.
const MIN_RELOAD_GRACE_SECS: u64 = 15;
const FAILED_LOGIN_WINDOW: Duration = Duration::from_secs(60);

/// Command line arguments for token login.
#[derive(Args, Clone, Debug)]
pub struct TokenAuthArgs {
    /// Authenticate requests by the token in their Authorization header
    /// (Bearer, or the password of Basic), accepting the tokens whose
    /// SHA-256 is listed in this JSON file. The file is re-read when it
    /// changes. Requests without valid credentials get a 401 challenge.
    #[clap(long, value_name = "PATH")]
    pub auth_token_file: Option<PathBuf>,

    /// Also accept OpenID Connect ID tokens (JWTs) from the issuers this
    /// JSON file describes, as CI systems and identity providers issue.
    #[clap(long, value_name = "PATH")]
    pub auth_oidc_config: Option<PathBuf>,

    /// The realm named in authentication challenges.
    #[clap(long, value_name = "REALM", default_value = "Mononoke")]
    pub auth_realm: String,

    /// Allow token login without --acl-file. Every token holder can then
    /// read and write every repo.
    #[clap(long)]
    pub auth_allow_all_authenticated: bool,

    /// A proxy in front of this server terminates TLS, so token login may
    /// be served over plain HTTP on an address that is not loopback. The
    /// proxy must be the only way to reach the server, and must limit
    /// failed logins itself: this server sees only the proxy's address.
    #[clap(long)]
    pub auth_behind_tls_proxy: bool,

    /// How long the tokens and ACLs in force stay in use while the token
    /// file or the ACL file fails to load. After that every token is
    /// refused and health checks fail, until the file loads again.
    #[clap(long, value_name = "SECONDS", default_value_t = 60)]
    pub auth_reload_grace_secs: u64,

    /// Failed logins allowed from one address in a minute. Further logins
    /// from it get 429 until the minute ends. 0 turns the limit off.
    #[clap(long, value_name = "COUNT", default_value_t = 20)]
    pub auth_failed_login_limit: u32,
}

/// What a server tells token login about itself.
pub struct ServerSetup<'a> {
    /// The server's ACLs.
    pub acl_provider: &'a Arc<dyn AclProvider>,
    /// Whether the server terminates TLS itself.
    pub serves_tls: bool,
    /// The host or address the server listens on.
    pub listen_host: &'a str,
}

impl TokenAuthArgs {
    /// Token login as configured for `server`, or `None` when it is not
    /// configured. Fails for a setup that would authenticate clients and
    /// then not protect anything.
    pub fn build(&self, server: ServerSetup<'_>) -> Result<Option<TokenAuth>> {
        ensure!(
            self.auth_reload_grace_secs >= MIN_RELOAD_GRACE_SECS,
            "--auth-reload-grace-secs must be at least {MIN_RELOAD_GRACE_SECS}"
        );
        let reload_grace = Duration::from_secs(self.auth_reload_grace_secs);
        let mut authenticators: Vec<ArcTokenAuthenticator> = Vec::new();
        if let Some(path) = &self.auth_token_file {
            let authenticator = TokenFileAuthenticator::new(path)?.with_reload_grace(reload_grace);
            authenticators.push(Arc::new(authenticator));
            info!("Token login enabled with token file {}", path.display());
        }
        if let Some(path) = &self.auth_oidc_config {
            authenticators.push(Arc::new(OidcAuthenticator::from_config_file(path)?));
            info!("Token login enabled with OIDC config {}", path.display());
        }
        let authenticator: ArcTokenAuthenticator = match authenticators.len() {
            0 => return Ok(None),
            1 => authenticators.remove(0),
            _ => Arc::new(ChainAuthenticator::new(authenticators)),
        };

        // The access control service of an internal build is not a file.
        let has_acls = cfg!(fbcode_build) || server.acl_provider.file_status().is_some();
        if !has_acls {
            if !self.auth_allow_all_authenticated {
                bail!(
                    "Token login needs --acl-file: without ACLs every token holder can read and \
                     write every repo. Pass --auth-allow-all-authenticated to run that way."
                );
            }
            warn!(
                "Token login without --acl-file: every token holder can read and write every repo"
            );
        }
        if !server.serves_tls && !is_loopback(server.listen_host) {
            if !self.auth_behind_tls_proxy {
                bail!(
                    "Token login over plain HTTP on {} would send tokens in clear text. Serve \
                     TLS, listen on a loopback address, or pass --auth-behind-tls-proxy if a \
                     proxy in front of this server terminates TLS.",
                    server.listen_host
                );
            }
            warn!(
                "Token login over plain HTTP on {}: tokens cross the network between the TLS \
                 proxy and this server in clear text",
                server.listen_host
            );
        }

        let mut token_auth = TokenAuth::new(authenticator, &self.auth_realm)?;
        let acl_provider = AssertUnwindSafe(server.acl_provider.clone());
        token_auth = token_auth
            .with_health_check(move || acl_file_health(acl_provider.as_ref(), reload_grace));
        // Behind a proxy every request comes from the proxy's address.
        if self.auth_failed_login_limit > 0 && !self.auth_behind_tls_proxy {
            token_auth = token_auth.with_failed_login_limit(FailedLoginLimit {
                max_failures: self.auth_failed_login_limit,
                window: FAILED_LOGIN_WINDOW,
            });
        }
        Ok(Some(token_auth))
    }
}

/// `Err` once ACLs that are re-read from a file have not loaded for longer
/// than `grace`: what the ACLs in force allow may have been taken away.
fn acl_file_health(acl_provider: &dyn AclProvider, grace: Duration) -> Result<(), String> {
    let Some(status) = acl_provider.file_status() else {
        return Ok(());
    };
    match status.last_read {
        Some(last_read) if last_read > grace => Err(format!(
            "the ACL file has not loaded for {}s: {}",
            last_read.as_secs(),
            status.error.as_deref().unwrap_or("it is not being re-read")
        )),
        _ => Ok(()),
    }
}

fn is_loopback(host: &str) -> bool {
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|addr| addr.is_loopback())
}

#[cfg(test)]
mod test {
    use clap::Parser;
    use http::HeaderValue;
    use http::StatusCode;
    use mononoke_macros::mononoke;
    use permission_checker::Acls;
    use permission_checker::InternalAclProvider;
    use tempfile::TempDir;

    use super::*;

    #[derive(Parser)]
    struct TestArgs {
        #[clap(flatten)]
        token_auth: TokenAuthArgs,
    }

    struct Fixture {
        dir: TempDir,
        acl_provider: Arc<dyn AclProvider>,
    }

    impl Fixture {
        /// A token file, and a server that has ACLs.
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("temp dir");
            std::fs::write(dir.path().join("tokens.json"), r#"{"tokens": []}"#).expect("writable");
            Self {
                dir,
                acl_provider: InternalAclProvider::new(Acls::default()),
            }
        }

        fn token_file(&self) -> String {
            let path = self.dir.path().join("tokens.json");
            path.to_str().expect("UTF-8").to_string()
        }

        /// What a TLS server with these arguments after the token file's
        /// makes of them.
        fn build(&self, args: &[&str]) -> Result<Option<TokenAuth>> {
            self.build_for(args, true, "0.0.0.0")
        }

        fn build_for(
            &self,
            args: &[&str],
            serves_tls: bool,
            listen_host: &str,
        ) -> Result<Option<TokenAuth>> {
            let token_file = self.token_file();
            let args = ["--auth-token-file", &token_file]
                .into_iter()
                .chain(args.iter().copied());
            parse(args).build(ServerSetup {
                acl_provider: &self.acl_provider,
                serves_tls,
                listen_host,
            })
        }
    }

    fn parse<'a>(args: impl IntoIterator<Item = &'a str>) -> TokenAuthArgs {
        TestArgs::parse_from(std::iter::once("test").chain(args)).token_auth
    }

    fn error(result: Result<Option<TokenAuth>>) -> String {
        match result {
            Ok(_) => panic!("should not start"),
            Err(e) => format!("{e:#}"),
        }
    }

    #[mononoke::test]
    fn token_login_is_off_by_default() {
        let fixture = Fixture::new();
        let token_auth = parse([]).build(ServerSetup {
            acl_provider: &fixture.acl_provider,
            serves_tls: false,
            listen_host: "0.0.0.0",
        });
        assert!(token_auth.expect("buildable").is_none());
    }

    #[mononoke::test]
    fn token_file_enables_token_login() {
        assert!(Fixture::new().build(&[]).expect("buildable").is_some());
    }

    #[mononoke::test]
    fn missing_token_file_fails_startup() {
        let fixture = Fixture::new();
        std::fs::remove_file(fixture.token_file()).expect("removable");
        assert!(fixture.build(&[]).is_err());
    }

    #[mononoke::test]
    fn invalid_realm_fails_startup() {
        assert!(Fixture::new().build(&["--auth-realm", "a\"b"]).is_err());
    }

    #[cfg(not(fbcode_build))]
    #[mononoke::test]
    fn token_login_without_acls_needs_the_opt_in() {
        let mut fixture = Fixture::new();
        fixture.acl_provider = Arc::new(permission_checker::DefaultAclProvider {});
        assert!(error(fixture.build(&[])).contains("needs --acl-file"));
        assert!(
            fixture
                .build(&["--auth-allow-all-authenticated"])
                .expect("opted in")
                .is_some()
        );
    }

    #[mononoke::test]
    fn plain_http_needs_loopback_or_a_tls_proxy() {
        let fixture = Fixture::new();
        for host in ["0.0.0.0", "::", "[::]", "192.0.2.1", "server.example.com"] {
            let message = error(fixture.build_for(&[], false, host));
            assert!(message.contains("clear text"), "{host}: {message}");
            assert!(
                fixture
                    .build_for(&["--auth-behind-tls-proxy"], false, host)
                    .expect("opted in")
                    .is_some(),
                "{host}"
            );
            assert!(fixture.build_for(&[], true, host).is_ok(), "{host}");
        }
        for host in ["127.0.0.1", "127.1.2.3", "::1", "[::1]", "localhost"] {
            assert!(fixture.build_for(&[], false, host).is_ok(), "{host}");
        }
    }

    #[mononoke::test]
    fn reload_grace_has_a_minimum() {
        let fixture = Fixture::new();
        assert!(error(fixture.build(&["--auth-reload-grace-secs", "5"])).contains("at least"));
        assert!(fixture.build(&["--auth-reload-grace-secs", "15"]).is_ok());
    }

    #[mononoke::test]
    async fn failed_logins_are_limited_unless_a_proxy_is_in_front() {
        let fixture = Fixture::new();
        let client = Some("192.0.2.1".parse().expect("an address"));
        let wrong = [HeaderValue::from_static("Bearer wrong")];
        let statuses = async |token_auth: Result<Option<TokenAuth>>| {
            let token_auth = token_auth.expect("buildable").expect("token login");
            let mut statuses = Vec::new();
            for _ in 0..3 {
                let failure = token_auth.authenticate(&wrong, client).await;
                statuses.push(failure.expect_err("refused").status());
            }
            statuses
        };
        let (refused, blocked) = (StatusCode::UNAUTHORIZED, StatusCode::TOO_MANY_REQUESTS);
        let limit = ["--auth-failed-login-limit", "2"];

        assert_eq!(
            statuses(fixture.build(&limit)).await,
            vec![refused, refused, blocked]
        );
        assert_eq!(
            statuses(fixture.build(&["--auth-failed-login-limit", "0"])).await,
            vec![refused, refused, refused]
        );
        // Every request would have the proxy's address.
        let behind_proxy = [limit[0], limit[1], "--auth-behind-tls-proxy"];
        assert_eq!(
            statuses(fixture.build_for(&behind_proxy, false, "0.0.0.0")).await,
            vec![refused, refused, refused]
        );
    }

    #[mononoke::test]
    fn acl_file_that_stops_loading_is_unhealthy_after_the_grace() {
        let grace = Duration::from_millis(100);
        let dir = tempfile::tempdir().expect("temp dir");
        let acl_file = dir.path().join("acls.json");
        std::fs::write(&acl_file, "{}").expect("writable");

        // ACLs that are not re-read do not go stale.
        let read_once = InternalAclProvider::from_file(&acl_file).expect("valid ACL file");
        let (reloaded, reloader) =
            InternalAclProvider::from_file_with_reloader(&acl_file).expect("valid ACL file");
        assert_eq!(acl_file_health(reloaded.as_ref(), grace), Ok(()));

        std::thread::sleep(2 * grace);
        assert_eq!(acl_file_health(read_once.as_ref(), grace), Ok(()));
        let reason = acl_file_health(reloaded.as_ref(), grace).expect_err("nothing re-read it");
        assert!(reason.contains("it is not being re-read"), "{reason}");

        std::fs::write(&acl_file, "{").expect("writable");
        assert!(reloader.reload().rejected.is_some());
        let reason = acl_file_health(reloaded.as_ref(), grace).expect_err("it does not load");
        assert!(reason.contains("does not parse"), "{reason}");

        std::fs::write(&acl_file, "{}").expect("writable");
        assert!(reloader.reload().rejected.is_none());
        assert_eq!(acl_file_health(reloaded.as_ref(), grace), Ok(()));
    }
}
