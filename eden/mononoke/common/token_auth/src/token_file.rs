/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::DateTime;
use chrono::SecondsFormat;
use chrono::Utc;
use permission_checker::MononokeIdentitySet;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use tracing::error;
use tracing::info;

use crate::AuthRejection;
use crate::TokenAuthenticator;

/// What minted tokens start with, so they are recognisable in configs and
/// to secret scanners.
pub const TOKEN_PREFIX: &str = "mnk_";

const DEFAULT_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// How long the tokens in force are accepted while the file fails to load.
pub const DEFAULT_RELOAD_GRACE: Duration = Duration::from_secs(60);

type Sha256Hash = [u8; 32];

/// The JSON token file.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TokenFile {
    pub tokens: Vec<TokenEntry>,
}

/// One token of a token file. The token itself is not stored.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TokenEntry {
    /// SHA-256 of the token, in hex.
    pub sha256: String,
    /// The identities the token grants, such as `USER:alice` or `GROUP:eng`.
    pub identities: MononokeIdentitySet,
    /// When the token stops being accepted, as an RFC 3339 timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

struct Grant {
    identities: MononokeIdentitySet,
    /// Unix seconds.
    expires_at: Option<i64>,
}

impl TokenEntry {
    fn grant(&self) -> Result<(Sha256Hash, Grant)> {
        let mut hash = Sha256Hash::default();
        hex::decode_to_slice(&self.sha256, &mut hash)
            .context("sha256 is not 64 hexadecimal digits")?;
        ensure!(!self.identities.is_empty(), "identities is empty");
        for identity in &self.identities {
            ensure!(
                !identity.id_type().is_empty() && !identity.id_data().is_empty(),
                "identity '{identity}' is not TYPE:data"
            );
        }
        let expires_at = self
            .expires
            .as_deref()
            .map(|expires| {
                DateTime::parse_from_rfc3339(expires)
                    .map(|expires| expires.timestamp())
                    .with_context(|| format!("expires '{expires}' is not an RFC 3339 timestamp"))
            })
            .transpose()?;
        Ok((
            hash,
            Grant {
                identities: self.identities.clone(),
                expires_at,
            },
        ))
    }
}

struct Table {
    grants: HashMap<Sha256Hash, Grant>,
}

impl Table {
    fn parse(content: &[u8]) -> Result<Self> {
        let file: TokenFile = serde_json::from_slice(content).context("Not a token file")?;
        let mut grants = HashMap::with_capacity(file.tokens.len());
        for (index, entry) in file.tokens.iter().enumerate() {
            let (hash, grant) = entry
                .grant()
                .with_context(|| format!("Invalid token entry {index}"))?;
            ensure!(
                grants.insert(hash, grant).is_none(),
                "Token entry {index} has the same sha256 as an earlier entry"
            );
        }
        Ok(Self { grants })
    }
}

struct ReloadState {
    next_check: Instant,
    /// SHA-256 of the file content the table in force was parsed from.
    content_hash: Sha256Hash,
    /// The failure of the last check, so a broken file is reported once.
    last_error: Option<String>,
    /// Set while checks fail, to the time of the first that failed.
    failing_since: Option<Instant>,
    /// Whether tokens are being refused because the file fails to load.
    refusing: bool,
}

/// Accepts the tokens listed, by SHA-256, in a JSON file. The file is read
/// again when it changes. A file that cannot be read or parsed leaves the
/// previous tokens in force for a grace period, counted from the first
/// check that failed, and then none are accepted until it loads: an edit
/// that revokes a token must not be lost to a typo.
pub struct TokenFileAuthenticator {
    path: PathBuf,
    table: RwLock<Arc<Table>>,
    reload: Mutex<ReloadState>,
    check_interval: Duration,
    reload_grace: Duration,
}

impl TokenFileAuthenticator {
    pub fn new(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let content = std::fs::read(&path)
            .with_context(|| format!("Failed to read token file {}", path.display()))?;
        let table = Table::parse(&content)
            .with_context(|| format!("Failed to load token file {}", path.display()))?;
        info!(
            "Loaded {} tokens from {}",
            table.grants.len(),
            path.display()
        );
        Ok(Self {
            path,
            table: RwLock::new(Arc::new(table)),
            reload: Mutex::new(ReloadState {
                next_check: Instant::now() + DEFAULT_CHECK_INTERVAL,
                content_hash: sha256(&content),
                last_error: None,
                failing_since: None,
                refusing: false,
            }),
            check_interval: DEFAULT_CHECK_INTERVAL,
            reload_grace: DEFAULT_RELOAD_GRACE,
        })
    }

    /// How long the tokens in force are accepted while the file fails to
    /// load. After that every token is refused until it loads.
    pub fn with_reload_grace(mut self, reload_grace: Duration) -> Self {
        self.reload_grace = reload_grace;
        self
    }

    /// How long an edit to the file can go unnoticed. The file is only
    /// looked at when a token or the authenticator's health is checked.
    pub fn with_check_interval(mut self, check_interval: Duration) -> Self {
        self.check_interval = check_interval;
        self.reload_state().next_check = Instant::now() + check_interval;
        self
    }

    fn reload_state(&self) -> std::sync::MutexGuard<'_, ReloadState> {
        self.reload
            .lock()
            .expect("should not be poisoned: nothing panics while holding it")
    }

    fn table(&self) -> Arc<Table> {
        self.table
            .read()
            .expect("should not be poisoned: nothing panics while holding it")
            .clone()
    }

    /// The file's table, if its content is not what is in force.
    async fn read_if_changed(&self) -> Result<Option<(Table, Sha256Hash)>> {
        let content = tokio::fs::read(&self.path)
            .await
            .context("Failed to read")?;
        let hash = sha256(&content);
        if hash == self.reload_state().content_hash {
            return Ok(None);
        }
        Ok(Some((Table::parse(&content)?, hash)))
    }

    async fn reload_if_due(&self) {
        {
            let mut state = self.reload_state();
            let now = Instant::now();
            if now < state.next_check {
                return;
            }
            // Only the caller that moves the deadline reads the file.
            state.next_check = now + self.check_interval;
        }
        let loaded = self.read_if_changed().await;
        let mut state = self.reload_state();
        match loaded {
            Ok(loaded) => {
                if let Some((table, hash)) = loaded {
                    info!(
                        "Reloaded {} tokens from {}",
                        table.grants.len(),
                        self.path.display()
                    );
                    *self
                        .table
                        .write()
                        .expect("should not be poisoned: nothing panics while holding it") =
                        Arc::new(table);
                    state.content_hash = hash;
                }
                if state.refusing {
                    info!("Token file {} loads again", self.path.display());
                }
                state.last_error = None;
                state.failing_since = None;
                state.refusing = false;
            }
            Err(e) => {
                let message = format!("{e:#}");
                if state.last_error.as_ref() != Some(&message) {
                    error!(
                        "Token file {} was not reloaded; the previous tokens stay in force for \
                         up to {}s: {}",
                        self.path.display(),
                        self.reload_grace.as_secs(),
                        message
                    );
                    state.last_error = Some(message);
                }
                state.failing_since.get_or_insert_with(Instant::now);
            }
        }
    }

    /// Why no token can be accepted, when the file has been failing to
    /// load for longer than the grace period.
    fn refusal(&self) -> Option<String> {
        let mut state = self.reload_state();
        let failing_for = state.failing_since?.elapsed();
        if failing_for <= self.reload_grace {
            return None;
        }
        if !state.refusing {
            state.refusing = true;
            error!(
                "Token file {} has not loaded for {}s: every token is refused until it does",
                self.path.display(),
                failing_for.as_secs()
            );
        }
        Some(format!(
            "token file {} has not loaded for {}s: {}",
            self.path.display(),
            failing_for.as_secs(),
            state.last_error.as_deref().unwrap_or("unknown error")
        ))
    }
}

#[async_trait]
impl TokenAuthenticator for TokenFileAuthenticator {
    async fn authenticate(&self, token: &str) -> Result<MononokeIdentitySet, AuthRejection> {
        self.reload_if_due().await;
        if let Some(reason) = self.refusal() {
            return Err(AuthRejection::Unavailable(reason));
        }
        let table = self.table();
        let grant = table
            .grants
            .get(&sha256(token.as_bytes()))
            .ok_or_else(|| AuthRejection::Invalid("unknown token".to_string()))?;
        if grant
            .expires_at
            .is_some_and(|expires_at| Utc::now().timestamp() >= expires_at)
        {
            return Err(AuthRejection::Invalid("token has expired".to_string()));
        }
        Ok(grant.identities.clone())
    }

    async fn health(&self) -> Result<(), String> {
        self.reload_if_due().await;
        match self.refusal() {
            Some(reason) => Err(reason),
            None => Ok(()),
        }
    }
}

fn sha256(data: &[u8]) -> Sha256Hash {
    Sha256::digest(data).into()
}

/// What a token file that loads holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TokenFileSummary {
    pub tokens: usize,
    /// Tokens whose `expires` has passed.
    pub expired: usize,
    /// Tokens without `expires`.
    pub without_expiry: usize,
}

/// Checks that a server would load the token file at `path`.
pub fn check_token_file(path: impl AsRef<Path>) -> Result<TokenFileSummary> {
    let path = path.as_ref();
    let content = std::fs::read(path)
        .with_context(|| format!("Failed to read token file {}", path.display()))?;
    let table = Table::parse(&content)
        .with_context(|| format!("Failed to load token file {}", path.display()))?;
    let now = Utc::now().timestamp();
    let expiries = || table.grants.values().map(|grant| grant.expires_at);
    Ok(TokenFileSummary {
        tokens: table.grants.len(),
        expired: expiries()
            .filter(|expires_at| expires_at.is_some_and(|expires_at| now >= expires_at))
            .count(),
        without_expiry: expiries().filter(Option::is_none).count(),
    })
}

/// The `sha256` of a token file entry for `token`.
pub fn hash_token(token: &str) -> String {
    hex::encode(sha256(token.as_bytes()))
}

/// A new token and the token file entry that accepts it.
pub struct MintedToken {
    pub token: String,
    pub entry: TokenEntry,
}

/// Mints a random token granting `identities`.
pub fn mint_token(
    identities: MononokeIdentitySet,
    expires: Option<DateTime<Utc>>,
    description: Option<String>,
) -> Result<MintedToken> {
    let mut random = [0u8; 32];
    openssl::rand::rand_bytes(&mut random).context("Failed to generate a random token")?;
    let token = format!("{TOKEN_PREFIX}{}", URL_SAFE_NO_PAD.encode(random));
    let entry = TokenEntry {
        sha256: hash_token(&token),
        identities,
        expires: expires.map(|expires| expires.to_rfc3339_opts(SecondsFormat::Secs, true)),
        description,
    };
    entry.grant().context("Invalid token entry")?;
    Ok(MintedToken { token, entry })
}

#[cfg(test)]
mod test {
    use mononoke_macros::mononoke;
    use permission_checker::MononokeIdentity;
    use tempfile::TempDir;

    use super::*;

    fn identities(ids: &[&str]) -> MononokeIdentitySet {
        ids.iter()
            .map(|id| id.parse::<MononokeIdentity>().expect("TYPE:data"))
            .collect()
    }

    fn entry(token: &str, ids: &[&str], expires: Option<&str>) -> String {
        let expires = expires
            .map(|expires| format!(r#", "expires": "{expires}""#))
            .unwrap_or_default();
        let ids = serde_json::to_string(ids).expect("serializable");
        format!(
            r#"{{"sha256": "{}", "identities": {ids}{expires}}}"#,
            hash_token(token)
        )
    }

    fn file(entries: &[String]) -> String {
        format!(r#"{{"tokens": [{}]}}"#, entries.join(", "))
    }

    struct Fixture {
        _dir: TempDir,
        path: PathBuf,
    }

    impl Fixture {
        fn new(content: &str) -> Self {
            let dir = tempfile::tempdir().expect("temp dir");
            let path = dir.path().join("tokens.json");
            std::fs::write(&path, content).expect("writable");
            Self { _dir: dir, path }
        }

        fn write(&self, content: &str) {
            std::fs::write(&self.path, content).expect("writable");
        }

        /// An authenticator that looks at the file on every check.
        fn authenticator(&self) -> TokenFileAuthenticator {
            TokenFileAuthenticator::new(&self.path)
                .expect("valid token file")
                .with_check_interval(Duration::ZERO)
        }
    }

    fn load_error(content: &str) -> String {
        let fixture = Fixture::new(content);
        match TokenFileAuthenticator::new(&fixture.path) {
            Ok(_) => panic!("{content} should not load"),
            Err(e) => format!("{e:#}"),
        }
    }

    fn invalid(reason: &str) -> Result<MononokeIdentitySet, AuthRejection> {
        Err(AuthRejection::Invalid(reason.to_string()))
    }

    #[mononoke::test]
    async fn listed_token_grants_its_identities() {
        let fixture = Fixture::new(&file(&[
            entry("alice-token", &["USER:alice", "GROUP:eng"], None),
            entry("bob-token", &["USER:bob"], None),
        ]));
        let authenticator = fixture.authenticator();
        assert_eq!(
            authenticator.authenticate("alice-token").await,
            Ok(identities(&["USER:alice", "GROUP:eng"]))
        );
        assert_eq!(
            authenticator.authenticate("bob-token").await,
            Ok(identities(&["USER:bob"]))
        );
    }

    #[mononoke::test]
    async fn unknown_token_is_rejected() {
        let fixture = Fixture::new(&file(&[entry("alice-token", &["USER:alice"], None)]));
        let authenticator = fixture.authenticator();
        assert_eq!(
            authenticator.authenticate("other").await,
            invalid("unknown token")
        );
        assert_eq!(
            authenticator.authenticate("").await,
            invalid("unknown token")
        );
        assert_eq!(
            authenticator.authenticate(&hash_token("alice-token")).await,
            invalid("unknown token"),
            "the stored hash is not a token"
        );
    }

    #[mononoke::test]
    async fn expired_token_is_rejected() {
        let fixture = Fixture::new(&file(&[
            entry("old", &["USER:alice"], Some("2001-01-01T00:00:00Z")),
            entry("current", &["USER:bob"], Some("2999-01-01T00:00:00+02:00")),
        ]));
        let authenticator = fixture.authenticator();
        assert_eq!(
            authenticator.authenticate("old").await,
            invalid("token has expired")
        );
        assert_eq!(
            authenticator.authenticate("current").await,
            Ok(identities(&["USER:bob"]))
        );
    }

    #[mononoke::test]
    async fn edited_file_is_read_again() {
        let fixture = Fixture::new(&file(&[entry("alice-token", &["USER:alice"], None)]));
        let authenticator = fixture.authenticator();
        assert!(authenticator.authenticate("alice-token").await.is_ok());

        fixture.write(&file(&[entry("bob-token", &["USER:bob"], None)]));
        assert_eq!(
            authenticator.authenticate("bob-token").await,
            Ok(identities(&["USER:bob"])),
            "a token added to the file is accepted"
        );
        assert_eq!(
            authenticator.authenticate("alice-token").await,
            invalid("unknown token"),
            "a token removed from the file is revoked"
        );
    }

    #[mononoke::test]
    async fn edit_waits_for_the_check_interval() {
        let fixture = Fixture::new(&file(&[entry("alice-token", &["USER:alice"], None)]));
        let authenticator = TokenFileAuthenticator::new(&fixture.path)
            .expect("valid token file")
            .with_check_interval(Duration::from_secs(3600));
        fixture.write(&file(&[]));
        assert!(authenticator.authenticate("alice-token").await.is_ok());
    }

    #[mononoke::test]
    async fn broken_edit_keeps_the_previous_tokens() {
        let fixture = Fixture::new(&file(&[entry("alice-token", &["USER:alice"], None)]));
        let authenticator = fixture.authenticator();

        fixture.write("not json");
        assert!(authenticator.authenticate("alice-token").await.is_ok());

        fixture.write(&file(&[
            entry("bob-token", &["USER:bob"], None),
            entry("carol-token", &[], None),
        ]));
        assert!(authenticator.authenticate("alice-token").await.is_ok());
        assert_eq!(
            authenticator.authenticate("bob-token").await,
            invalid("unknown token"),
            "no part of a file with an invalid entry is applied"
        );

        std::fs::remove_file(&fixture.path).expect("removable");
        assert!(authenticator.authenticate("alice-token").await.is_ok());

        fixture.write(&file(&[entry("bob-token", &["USER:bob"], None)]));
        assert!(authenticator.authenticate("bob-token").await.is_ok());
        assert_eq!(
            authenticator.authenticate("alice-token").await,
            invalid("unknown token"),
            "a repaired file is applied"
        );
    }

    fn unavailable(result: Result<MononokeIdentitySet, AuthRejection>) -> String {
        match result {
            Err(AuthRejection::Unavailable(reason)) => reason,
            other => panic!("expected the token not to be checked, got {other:?}"),
        }
    }

    #[mononoke::test]
    async fn every_token_is_refused_once_the_file_fails_for_longer_than_the_grace() {
        let fixture = Fixture::new(&file(&[entry("alice-token", &["USER:alice"], None)]));
        let authenticator = fixture
            .authenticator()
            .with_reload_grace(Duration::from_millis(200));

        // An edit that was meant to revoke the token, with a typo.
        fixture.write(r#"{"tokens": []"#);
        assert!(authenticator.authenticate("alice-token").await.is_ok());
        assert_eq!(authenticator.health().await, Ok(()));

        tokio::time::sleep(Duration::from_millis(300)).await;
        let reason = unavailable(authenticator.authenticate("alice-token").await);
        assert!(reason.contains("has not loaded"), "{reason}");
        assert!(reason.contains("Not a token file"), "{reason}");
        unavailable(authenticator.authenticate("unknown").await);
        assert!(authenticator.health().await.is_err());

        // The same for a file that is gone.
        std::fs::remove_file(&fixture.path).expect("removable");
        unavailable(authenticator.authenticate("alice-token").await);

        fixture.write(&file(&[entry("bob-token", &["USER:bob"], None)]));
        assert!(authenticator.authenticate("bob-token").await.is_ok());
        assert_eq!(
            authenticator.authenticate("alice-token").await,
            invalid("unknown token")
        );
        assert_eq!(authenticator.health().await, Ok(()));
    }

    #[mononoke::test]
    async fn grace_counts_from_the_first_check_that_failed() {
        let fixture = Fixture::new(&file(&[entry("alice-token", &["USER:alice"], None)]));
        let authenticator = fixture
            .authenticator()
            .with_reload_grace(Duration::from_millis(200));

        // Nothing looks at the file while no token is checked. However long
        // that was, the tokens in force stay for the grace period after
        // the first check that finds the file broken.
        tokio::time::sleep(Duration::from_millis(300)).await;
        fixture.write("not json");
        assert!(authenticator.authenticate("alice-token").await.is_ok());
        assert_eq!(authenticator.health().await, Ok(()));

        tokio::time::sleep(Duration::from_millis(300)).await;
        unavailable(authenticator.authenticate("alice-token").await);
    }

    #[mononoke::test]
    fn check_summarizes_a_token_file() {
        let fixture = Fixture::new(&file(&[
            entry("a", &["USER:alice"], None),
            entry("b", &["USER:bob"], Some("2001-01-01T00:00:00Z")),
            entry("c", &["USER:carol"], Some("2999-01-01T00:00:00Z")),
        ]));
        assert_eq!(
            check_token_file(&fixture.path).expect("loads"),
            TokenFileSummary {
                tokens: 3,
                expired: 1,
                without_expiry: 1,
            }
        );
        fixture.write(r#"{"tokens": [{"sha256": "abc", "identities": ["USER:alice"]}]}"#);
        let error = format!(
            "{:#}",
            check_token_file(&fixture.path).expect_err("invalid")
        );
        assert!(error.contains("Invalid token entry 0"), "{error}");
        assert!(check_token_file(fixture.path.with_extension("missing")).is_err());
    }

    #[mononoke::test]
    fn missing_file_is_an_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert!(TokenFileAuthenticator::new(dir.path().join("missing.json")).is_err());
    }

    #[mononoke::test]
    fn invalid_files_do_not_load() {
        assert!(load_error("not json").contains("Not a token file"));
        assert!(load_error("{}").contains("tokens"));
        assert!(
            load_error(r#"{"tokens": [], "extra": 1}"#).contains("extra"),
            "unknown top-level fields are rejected"
        );
        let hash = hash_token("t");
        assert!(
            load_error(&format!(
                r#"{{"tokens": [{{"sha256": "{hash}", "identities": ["USER:a"], "expiry": "2001-01-01T00:00:00Z"}}]}}"#
            ))
            .contains("expiry"),
            "a misspelt field is rejected rather than ignored"
        );
        assert!(
            load_error(&format!(
                r#"{{"tokens": [{{"sha256": "{hash}", "identities": ["USER:a"], "expires": "tomorrow"}}]}}"#
            ))
            .contains("RFC 3339")
        );
        assert!(
            load_error(r#"{"tokens": [{"sha256": "abcd", "identities": ["USER:a"]}]}"#)
                .contains("64 hexadecimal digits")
        );
        assert!(load_error(&file(&[entry("t", &[], None)])).contains("identities is empty"));
        assert!(load_error(&file(&[entry("t", &["alice"], None)])).contains("TYPE:data"));
        assert!(load_error(&file(&[entry("t", &["USER:"], None)])).contains("TYPE:data"));
        assert!(
            load_error(&file(&[
                entry("t", &["USER:a"], None),
                entry("t", &["USER:b"], None)
            ]))
            .contains("same sha256")
        );
    }

    #[mononoke::test]
    fn empty_token_list_loads() {
        let fixture = Fixture::new(&file(&[]));
        assert!(TokenFileAuthenticator::new(&fixture.path).is_ok());
    }

    #[mononoke::test]
    async fn minted_token_is_accepted_by_its_entry() {
        let expires = DateTime::parse_from_rfc3339("2999-01-01T00:00:00Z")
            .expect("RFC 3339")
            .with_timezone(&Utc);
        let minted = mint_token(
            identities(&["USER:alice", "GROUP:eng"]),
            Some(expires),
            Some("laptop".to_string()),
        )
        .expect("mintable");
        assert!(minted.token.starts_with(TOKEN_PREFIX));
        assert_eq!(minted.token.len(), TOKEN_PREFIX.len() + 43);
        assert_eq!(
            minted.entry.expires.as_deref(),
            Some("2999-01-01T00:00:00Z")
        );
        let other = mint_token(identities(&["USER:alice"]), None, None).expect("mintable");
        assert_ne!(minted.token, other.token);

        let content = serde_json::to_string(&TokenFile {
            tokens: vec![minted.entry, other.entry],
        })
        .expect("serializable");
        assert!(!content.contains(&minted.token), "the token is not stored");
        let fixture = Fixture::new(&content);
        assert_eq!(
            fixture.authenticator().authenticate(&minted.token).await,
            Ok(identities(&["USER:alice", "GROUP:eng"]))
        );
    }

    #[mononoke::test]
    fn minting_without_identities_fails() {
        assert!(mint_token(MononokeIdentitySet::new(), None, None).is_err());
    }
}
