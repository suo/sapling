/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Authentication with OpenID Connect ID tokens: JWTs signed by an issuer
//! whose public keys are published as a JWKS.

use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use chrono::Utc;
use http::Uri;
use http_body_util::BodyExt;
use http_body_util::Empty;
use http_body_util::Limited;
use hyper_openssl::client::legacy::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use openssl::bn::BigNum;
use openssl::ec::EcGroup;
use openssl::ec::EcKey;
use openssl::ecdsa::EcdsaSig;
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::PKey;
use openssl::pkey::Public;
use openssl::rsa::Rsa;
use openssl::sign::Verifier;
use permission_checker::MononokeIdentity;
use permission_checker::MononokeIdentitySet;
use serde::Deserialize;
use serde_json::Map;
use serde_json::Value;
use tracing::info;
use tracing::warn;

use crate::AuthRejection;
use crate::TokenAuthenticator;

/// Clock difference tolerated between the issuer and this server.
const LEEWAY_SECS: i64 = 60;
const DEFAULT_JWKS_REFRESH: Duration = Duration::from_secs(3600);
const DEFAULT_JWKS_MAX_AGE: Duration = Duration::from_secs(24 * 3600);
const DEFAULT_MAX_TOKEN_LIFETIME_SECS: u64 = 24 * 3600;
/// The longest identity a claim may give.
const MAX_IDENTITY_BYTES: usize = 256;
/// How often keys may be fetched again because a token names a key that is
/// not known, or because the last fetch failed.
const MIN_JWKS_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const JWKS_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_JWKS_BYTES: usize = 1 << 20;
const MIN_RSA_BITS: u32 = 2048;

type HttpsClient = Client<HttpsConnector<HttpConnector>, Empty<Bytes>>;

/// The JSON OIDC config: the issuers whose tokens are accepted.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OidcConfig {
    pub issuers: Vec<IssuerConfig>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssuerConfig {
    /// The `iss` claim of the issuer's tokens.
    pub issuer: String,
    /// A token's `aud` claim must contain one of these.
    pub audiences: Vec<String>,
    /// The issuer's keys, as a JWKS file. Read again when it is older than
    /// `jwks_refresh_secs` or a token names a key that is not in it.
    #[serde(default)]
    pub jwks_file: Option<PathBuf>,
    /// The issuer's keys, as an `https` URL serving a JWKS.
    #[serde(default)]
    pub jwks_url: Option<String>,
    /// How long keys are used before they are fetched again. Default 3600.
    #[serde(default)]
    pub jwks_refresh_secs: Option<u64>,
    /// How long keys are used while fetching them again fails. After that
    /// the issuer's tokens are refused: a key the issuer has withdrawn must
    /// not stay trusted for as long as the issuer cannot be reached.
    /// Default 86400.
    #[serde(default)]
    pub jwks_max_age_secs: Option<u64>,
    /// The longest time before its `exp` that a token is accepted, which
    /// bounds how long a leaked token is of use. Default 86400.
    #[serde(default)]
    pub max_token_lifetime_secs: Option<u64>,
    /// The signature algorithms accepted. Default `["RS256", "ES256"]`.
    #[serde(default)]
    pub algorithms: Option<Vec<Algorithm>>,
    /// Claims a token must have, with exactly these values.
    #[serde(default)]
    pub required_claims: BTreeMap<String, Value>,
    /// Put before every claim value that becomes an identity, so that
    /// `"ci:"` turns the `sub` "alice" into `USER:ci:alice`. Without a
    /// prefix the issuer can name any identity of its mapped types, such
    /// as the `USER:alice` of a token file or of another issuer; an empty
    /// prefix has to be asked for.
    pub identity_prefix: String,
    /// The identities a token is given.
    pub identities: Vec<IdentityMappingConfig>,
}

/// Either `{"type": "USER", "claim": "email"}`, an identity of that type
/// for the claim's value, or `{"identity": "GROUP:ci"}`, an identity every
/// token of the issuer gets.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityMappingConfig {
    #[serde(default, rename = "type")]
    pub id_type: Option<String>,
    #[serde(default)]
    pub claim: Option<String>,
    /// Whether the claim is a list of strings, each of which becomes an
    /// identity, rather than one string.
    #[serde(default)]
    pub list: bool,
    #[serde(default)]
    pub identity: Option<MononokeIdentity>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
pub enum Algorithm {
    RS256,
    ES256,
}

impl Algorithm {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "RS256" => Some(Self::RS256),
            "ES256" => Some(Self::ES256),
            _ => None,
        }
    }
}

enum IdentityMapping {
    Claim {
        id_type: String,
        claim: String,
        list: bool,
    },
    Fixed(MononokeIdentity),
}

impl IdentityMapping {
    fn from_config(config: &IdentityMappingConfig) -> Result<Self> {
        match (&config.id_type, &config.claim, &config.identity) {
            (Some(id_type), Some(claim), None) => {
                ensure!(
                    !id_type.is_empty() && !claim.is_empty(),
                    "type and claim cannot be empty"
                );
                Ok(Self::Claim {
                    id_type: id_type.clone(),
                    claim: claim.clone(),
                    list: config.list,
                })
            }
            (None, None, Some(identity)) => {
                ensure!(
                    !identity.id_type().is_empty() && !identity.id_data().is_empty(),
                    "identity '{identity}' is not TYPE:data"
                );
                ensure!(!config.list, "list goes with type and claim");
                Ok(Self::Fixed(identity.clone()))
            }
            _ => bail!("an identity mapping is either type and claim, or identity"),
        }
    }
}

struct VerificationKey {
    kid: Option<String>,
    algorithm: Algorithm,
    key: PKey<Public>,
}

struct KeySet {
    keys: Vec<VerificationKey>,
}

#[derive(Deserialize)]
struct Jwks {
    keys: Vec<Value>,
}

#[derive(Deserialize)]
struct Jwk {
    kty: String,
    #[serde(default)]
    kid: Option<String>,
    #[serde(default, rename = "use")]
    key_use: Option<String>,
    #[serde(default)]
    alg: Option<String>,
    #[serde(default)]
    crv: Option<String>,
    #[serde(default)]
    n: Option<String>,
    #[serde(default)]
    e: Option<String>,
    #[serde(default)]
    x: Option<String>,
    #[serde(default)]
    y: Option<String>,
}

fn base64url(data: &str) -> Result<Vec<u8>> {
    // Some issuers pad, although the JOSE specifications say not to.
    URL_SAFE_NO_PAD
        .decode(data.trim_end_matches('='))
        .context("not base64url")
}

impl Jwk {
    /// The key, or `None` if it is not one for verifying RS256 or ES256
    /// signatures.
    fn verification_key(&self) -> Result<Option<VerificationKey>> {
        if self
            .key_use
            .as_deref()
            .is_some_and(|key_use| key_use != "sig")
        {
            return Ok(None);
        }
        let field = |name: &str, value: &Option<String>| -> Result<BigNum> {
            let value = value
                .as_deref()
                .with_context(|| format!("JWK has no {name}"))?;
            Ok(BigNum::from_slice(&base64url(value)?)?)
        };
        let (algorithm, key) = match (self.kty.as_str(), self.crv.as_deref()) {
            ("RSA", _) => {
                let rsa = Rsa::from_public_components(field("n", &self.n)?, field("e", &self.e)?)?;
                ensure!(
                    rsa.size() * 8 >= MIN_RSA_BITS,
                    "RSA key is shorter than {MIN_RSA_BITS} bits"
                );
                (Algorithm::RS256, PKey::from_rsa(rsa)?)
            }
            ("EC", Some("P-256")) => {
                let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
                let x = field("x", &self.x)?;
                let y = field("y", &self.y)?;
                let key = EcKey::from_public_key_affine_coordinates(&group, &x, &y)?;
                key.check_key()?;
                (Algorithm::ES256, PKey::from_ec_key(key)?)
            }
            _ => return Ok(None),
        };
        if self
            .alg
            .as_deref()
            .is_some_and(|alg| Algorithm::from_name(alg) != Some(algorithm))
        {
            return Ok(None);
        }
        Ok(Some(VerificationKey {
            kid: self.kid.clone(),
            algorithm,
            key,
        }))
    }
}

impl KeySet {
    fn parse(content: &[u8]) -> Result<Self> {
        let jwks: Jwks = serde_json::from_slice(content).context("Not a JWKS")?;
        let mut keys = Vec::new();
        for (index, jwk) in jwks.keys.into_iter().enumerate() {
            // Keys of other kinds, for other uses, are passed over.
            let Ok(jwk) = serde_json::from_value::<Jwk>(jwk) else {
                continue;
            };
            if let Some(key) = jwk
                .verification_key()
                .with_context(|| format!("Invalid key {index} in JWKS"))?
            {
                keys.push(key);
            }
        }
        ensure!(!keys.is_empty(), "JWKS has no RS256 or ES256 signing key");
        Ok(Self { keys })
    }

    fn has_kid(&self, kid: &str) -> bool {
        self.keys.iter().any(|key| key.kid.as_deref() == Some(kid))
    }

    /// Whether one of the keys a token may have been signed with made
    /// `signature` over `message`.
    fn verify(
        &self,
        algorithm: Algorithm,
        kid: Option<&str>,
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), String> {
        let signature = match algorithm {
            Algorithm::RS256 => signature.to_vec(),
            // JWTs carry the two integers of an ECDSA signature back to
            // back; OpenSSL takes them as DER.
            Algorithm::ES256 => es256_signature_der(signature)
                .ok_or_else(|| "malformed ES256 signature".to_string())?,
        };
        let mut candidates = self
            .keys
            .iter()
            .filter(|key| key.algorithm == algorithm)
            .filter(|key| kid.is_none() || key.kid.as_deref() == kid)
            .peekable();
        if candidates.peek().is_none() {
            return Err(match kid {
                Some(kid) => format!("the issuer has no {algorithm:?} key '{kid}'"),
                None => format!("the issuer has no {algorithm:?} key"),
            });
        }
        for candidate in candidates {
            let verified = Verifier::new(MessageDigest::sha256(), &candidate.key)
                .and_then(|mut verifier| verifier.verify_oneshot(&signature, message))
                .unwrap_or(false);
            if verified {
                return Ok(());
            }
        }
        Err("signature does not verify".to_string())
    }
}

fn es256_signature_der(signature: &[u8]) -> Option<Vec<u8>> {
    if signature.len() != 64 {
        return None;
    }
    let (r, s) = signature.split_at(32);
    let r = BigNum::from_slice(r).ok()?;
    let s = BigNum::from_slice(s).ok()?;
    EcdsaSig::from_private_components(r, s).ok()?.to_der().ok()
}

enum JwksSource {
    File(PathBuf),
    Url(Uri),
}

struct KeysState {
    keys: Option<Arc<KeySet>>,
    loaded_at: Option<Instant>,
    attempted_at: Option<Instant>,
}

struct KeysIo {
    client: Option<HttpsClient>,
    /// Held while keys are loaded, so they are loaded once at a time.
    loading: tokio::sync::Mutex<()>,
}

/// An issuer's keys, loaded on demand and kept for a while.
struct Keys {
    issuer: String,
    source: JwksSource,
    /// The age at which keys are loaded again.
    refresh_age: Duration,
    /// The age at which keys are no longer used, loaded again or not.
    max_age: Duration,
    min_refresh_interval: Duration,
    state: RwLock<KeysState>,
    io: AssertUnwindSafe<KeysIo>,
}

impl Keys {
    fn state(&self) -> std::sync::RwLockReadGuard<'_, KeysState> {
        self.state
            .read()
            .expect("should not be poisoned: nothing panics while holding it")
    }

    fn state_mut(&self) -> std::sync::RwLockWriteGuard<'_, KeysState> {
        self.state
            .write()
            .expect("should not be poisoned: nothing panics while holding it")
    }

    /// The keys, if they are recent and include the key a token names.
    fn current(&self, kid: Option<&str>) -> Option<Arc<KeySet>> {
        let state = self.state();
        let keys = state.keys.as_ref()?;
        let recent = state
            .loaded_at
            .is_some_and(|loaded_at| loaded_at.elapsed() < self.refresh_age);
        (recent && kid.is_none_or(|kid| keys.has_kid(kid))).then(|| keys.clone())
    }

    /// The keys to verify a token with. When the keys on hand are old, or
    /// do not include the key the token names, they are loaded again, but
    /// not more often than every `min_refresh_interval`.
    async fn get(&self, kid: Option<&str>) -> Result<Arc<KeySet>, AuthRejection> {
        if let Some(keys) = self.current(kid) {
            return Ok(keys);
        }
        let _loading = self.io.loading.lock().await;
        if let Some(keys) = self.current(kid) {
            return Ok(keys);
        }
        let may_load = self
            .state()
            .attempted_at
            .is_none_or(|attempted_at| attempted_at.elapsed() >= self.min_refresh_interval);
        if may_load {
            self.state_mut().attempted_at = Some(Instant::now());
            match self.load().await {
                Ok(keys) => {
                    info!("Loaded {} signing keys of {}", keys.keys.len(), self.issuer);
                    let mut state = self.state_mut();
                    state.keys = Some(Arc::new(keys));
                    state.loaded_at = Some(Instant::now());
                }
                // Keys loaded earlier stay in use until they are too old.
                Err(e) => warn!("Failed to load signing keys of {}: {:#}", self.issuer, e),
            }
        }
        let state = self.state();
        state
            .keys
            .clone()
            .filter(|_| {
                state
                    .loaded_at
                    .is_some_and(|loaded_at| loaded_at.elapsed() < self.max_age)
            })
            .ok_or_else(|| {
                AuthRejection::Unavailable(format!(
                    "the signing keys of {} are not available",
                    self.issuer
                ))
            })
    }

    async fn load(&self) -> Result<KeySet> {
        let content = match &self.source {
            JwksSource::File(path) => tokio::fs::read(path)
                .await
                .with_context(|| format!("Failed to read {}", path.display()))?,
            JwksSource::Url(uri) => {
                let client = self
                    .io
                    .client
                    .as_ref()
                    .context("no HTTP client for a JWKS URL")?;
                tokio::time::timeout(JWKS_FETCH_TIMEOUT, fetch(client, uri))
                    .await
                    .with_context(|| format!("Timed out fetching {uri}"))?
                    .with_context(|| format!("Failed to fetch {uri}"))?
            }
        };
        KeySet::parse(&content)
    }
}

async fn fetch(client: &HttpsClient, uri: &Uri) -> Result<Vec<u8>> {
    let response = client.get(uri.clone()).await?;
    ensure!(
        response.status().is_success(),
        "status {}",
        response.status()
    );
    let body = Limited::new(response.into_body(), MAX_JWKS_BYTES)
        .collect()
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(body.to_bytes().to_vec())
}

struct Issuer {
    issuer: String,
    audiences: Vec<String>,
    algorithms: Vec<Algorithm>,
    required_claims: BTreeMap<String, Value>,
    max_token_lifetime_secs: i64,
    identity_prefix: String,
    identities: Vec<IdentityMapping>,
    keys: Keys,
}

impl Issuer {
    fn from_config(config: &IssuerConfig, min_refresh_interval: Duration) -> Result<Self> {
        ensure!(!config.issuer.is_empty(), "issuer is empty");
        ensure!(!config.audiences.is_empty(), "audiences is empty");
        ensure!(!config.identities.is_empty(), "identities is empty");
        let algorithms = config
            .algorithms
            .clone()
            .unwrap_or_else(|| vec![Algorithm::RS256, Algorithm::ES256]);
        ensure!(!algorithms.is_empty(), "algorithms is empty");
        let identities = config
            .identities
            .iter()
            .map(IdentityMapping::from_config)
            .collect::<Result<Vec<_>>>()?;
        let (source, client, keys) = match (&config.jwks_file, &config.jwks_url) {
            (Some(path), None) => {
                // A key file that is wrong should stop the server starting.
                let content = std::fs::read(path)
                    .with_context(|| format!("Failed to read {}", path.display()))?;
                let keys = KeySet::parse(&content)
                    .with_context(|| format!("Failed to load {}", path.display()))?;
                (JwksSource::File(path.clone()), None, Some(Arc::new(keys)))
            }
            (None, Some(url)) => {
                let uri: Uri = url
                    .parse()
                    .with_context(|| format!("jwks_url '{url}' is not a URL"))?;
                let loopback = matches!(uri.host(), Some("localhost" | "127.0.0.1" | "[::1]"));
                ensure!(
                    uri.scheme_str() == Some("https")
                        || (uri.scheme_str() == Some("http") && loopback),
                    "jwks_url '{url}' must be an https URL"
                );
                let connector = HttpsConnector::new().context("Failed to set up TLS")?;
                let client = Client::builder(TokioExecutor::new()).build(connector);
                (JwksSource::Url(uri), Some(client), None)
            }
            _ => bail!("exactly one of jwks_file and jwks_url is needed"),
        };
        let loaded_at = keys.as_ref().map(|_| Instant::now());
        let refresh_age = config
            .jwks_refresh_secs
            .map_or(DEFAULT_JWKS_REFRESH, Duration::from_secs);
        let max_age = config
            .jwks_max_age_secs
            .map_or(DEFAULT_JWKS_MAX_AGE.max(refresh_age), Duration::from_secs);
        ensure!(
            max_age >= refresh_age,
            "jwks_max_age_secs is less than jwks_refresh_secs"
        );
        let max_token_lifetime_secs = config
            .max_token_lifetime_secs
            .unwrap_or(DEFAULT_MAX_TOKEN_LIFETIME_SECS);
        ensure!(max_token_lifetime_secs > 0, "max_token_lifetime_secs is 0");
        ensure!(
            identity_is_printable(&config.identity_prefix),
            "identity_prefix has control characters or is too long"
        );
        Ok(Self {
            issuer: config.issuer.clone(),
            audiences: config.audiences.clone(),
            algorithms,
            required_claims: config.required_claims.clone(),
            max_token_lifetime_secs: i64::try_from(max_token_lifetime_secs).unwrap_or(i64::MAX),
            identity_prefix: config.identity_prefix.clone(),
            identities,
            keys: Keys {
                issuer: config.issuer.clone(),
                source,
                refresh_age,
                max_age,
                min_refresh_interval,
                state: RwLock::new(KeysState {
                    keys,
                    loaded_at,
                    attempted_at: loaded_at,
                }),
                io: AssertUnwindSafe(KeysIo {
                    client,
                    loading: tokio::sync::Mutex::new(()),
                }),
            },
        })
    }

    /// Checks the claims of a token whose signature verified.
    fn check_claims(&self, claims: &Map<String, Value>, now: i64) -> Result<(), String> {
        let expires = claims
            .get("exp")
            .and_then(numeric_date)
            .ok_or("token has no exp claim")?;
        if now >= expires.saturating_add(LEEWAY_SECS) {
            return Err("token has expired".to_string());
        }
        let lifetime_limit = now
            .saturating_add(self.max_token_lifetime_secs)
            .saturating_add(LEEWAY_SECS);
        if expires > lifetime_limit {
            return Err("token expires too far in the future".to_string());
        }
        if let Some(not_before) = claims.get("nbf") {
            let not_before = numeric_date(not_before).ok_or("malformed nbf claim")?;
            if now.saturating_add(LEEWAY_SECS) < not_before {
                return Err("token is not valid yet".to_string());
            }
        }
        let audience_matches = match claims.get("aud") {
            Some(Value::String(audience)) => self.audiences.contains(audience),
            Some(Value::Array(audiences)) => audiences
                .iter()
                .filter_map(Value::as_str)
                .any(|audience| self.audiences.iter().any(|accepted| accepted == audience)),
            _ => false,
        };
        if !audience_matches {
            return Err("token is for another audience".to_string());
        }
        for (claim, required) in &self.required_claims {
            if claims.get(claim) != Some(required) {
                return Err(format!("claim '{claim}' is not the required value"));
            }
        }
        Ok(())
    }

    fn identities(&self, claims: &Map<String, Value>) -> Result<MononokeIdentitySet, String> {
        let mut identities = MononokeIdentitySet::new();
        for mapping in &self.identities {
            match mapping {
                IdentityMapping::Fixed(identity) => {
                    identities.insert(identity.clone());
                }
                IdentityMapping::Claim {
                    id_type,
                    claim,
                    list,
                } => {
                    // A claim of the other shape is refused, not coerced:
                    // a list where one name is expected would otherwise
                    // let a token carry several.
                    let values = match (claims.get(claim), list) {
                        (None, _) => continue,
                        (Some(Value::String(value)), false) => vec![value.as_str()],
                        (Some(Value::Array(values)), true) => values
                            .iter()
                            .map(Value::as_str)
                            .collect::<Option<Vec<_>>>()
                            .ok_or_else(|| format!("claim '{claim}' is not a list of strings"))?,
                        (Some(_), false) => return Err(format!("claim '{claim}' is not a string")),
                        (Some(_), true) => {
                            return Err(format!("claim '{claim}' is not a list of strings"));
                        }
                    };
                    for value in values {
                        if value.is_empty() {
                            return Err(format!("claim '{claim}' is empty"));
                        }
                        let data = format!("{}{value}", self.identity_prefix);
                        if !identity_is_printable(&data) {
                            return Err(format!(
                                "claim '{claim}' has control characters or is too long"
                            ));
                        }
                        identities.insert(MononokeIdentity::from_legacy_type_data(
                            id_type.as_str(),
                            data,
                        ));
                    }
                }
            }
        }
        if identities.is_empty() {
            return Err("token maps to no identities".to_string());
        }
        Ok(identities)
    }
}

/// Whether identity data from a token can go into logs and error messages
/// as it is.
fn identity_is_printable(data: &str) -> bool {
    data.len() <= MAX_IDENTITY_BYTES && !data.chars().any(char::is_control)
}

/// A JWT NumericDate: seconds since the Unix epoch, possibly fractional.
fn numeric_date(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|seconds| seconds.is_finite())
            .map(|seconds| seconds as i64)
    })
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: String,
    #[serde(default)]
    kid: Option<String>,
    #[serde(default)]
    crit: Option<Value>,
}

/// Accepts OpenID Connect ID tokens of the configured issuers.
pub struct OidcAuthenticator {
    issuers: Vec<Issuer>,
}

impl OidcAuthenticator {
    pub fn from_config_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let content = std::fs::read(path)
            .with_context(|| format!("Failed to read OIDC config {}", path.display()))?;
        let config: OidcConfig = serde_json::from_slice(&content)
            .with_context(|| format!("Failed to parse OIDC config {}", path.display()))?;
        Self::from_config(&config)
            .with_context(|| format!("Invalid OIDC config {}", path.display()))
    }

    pub fn from_config(config: &OidcConfig) -> Result<Self> {
        Self::with_min_refresh_interval(config, MIN_JWKS_REFRESH_INTERVAL)
    }

    fn with_min_refresh_interval(
        config: &OidcConfig,
        min_refresh_interval: Duration,
    ) -> Result<Self> {
        ensure!(!config.issuers.is_empty(), "issuers is empty");
        let mut issuers: Vec<Issuer> = Vec::new();
        for issuer in &config.issuers {
            ensure!(
                issuers.iter().all(|other| other.issuer != issuer.issuer),
                "issuer '{}' is listed twice",
                issuer.issuer
            );
            issuers.push(
                Issuer::from_config(issuer, min_refresh_interval)
                    .with_context(|| format!("Invalid issuer '{}'", issuer.issuer))?,
            );
        }
        Ok(Self { issuers })
    }

    /// The `iss` of each issuer whose tokens are accepted.
    pub fn issuers(&self) -> Vec<&str> {
        self.issuers
            .iter()
            .map(|issuer| issuer.issuer.as_str())
            .collect()
    }

    /// The identities of `token` at the Unix time `now`.
    async fn authenticate_at(
        &self,
        token: &str,
        now: i64,
    ) -> Result<MononokeIdentitySet, AuthRejection> {
        let invalid = |reason: &str| AuthRejection::Invalid(reason.to_string());
        let (message, signature) = token.rsplit_once('.').ok_or_else(|| invalid("not a JWT"))?;
        let (header, claims) = message
            .split_once('.')
            .ok_or_else(|| invalid("not a JWT"))?;
        let decode = |part: &str| base64url(part).map_err(|_| invalid("not a JWT"));
        let header: JwtHeader =
            serde_json::from_slice(&decode(header)?).map_err(|_| invalid("not a JWT"))?;
        let claims: Map<String, Value> =
            serde_json::from_slice(&decode(claims)?).map_err(|_| invalid("not a JWT"))?;
        let signature = decode(signature)?;

        // The issuer claim only selects the keys the signature must verify
        // with; no other claim is looked at before it does.
        let issuer = claims
            .get("iss")
            .and_then(Value::as_str)
            .and_then(|iss| self.issuers.iter().find(|issuer| issuer.issuer == iss))
            .ok_or_else(|| invalid("token is not from a configured issuer"))?;
        let algorithm = Algorithm::from_name(&header.alg)
            .filter(|algorithm| issuer.algorithms.contains(algorithm))
            .ok_or_else(|| invalid("token is signed with an algorithm that is not accepted"))?;
        if header.crit.is_some() {
            return Err(invalid(
                "token has critical headers that are not understood",
            ));
        }
        let keys = issuer.keys.get(header.kid.as_deref()).await?;
        keys.verify(
            algorithm,
            header.kid.as_deref(),
            message.as_bytes(),
            &signature,
        )
        .map_err(AuthRejection::Invalid)?;
        issuer
            .check_claims(&claims, now)
            .map_err(AuthRejection::Invalid)?;
        issuer.identities(&claims).map_err(AuthRejection::Invalid)
    }
}

#[async_trait]
impl TokenAuthenticator for OidcAuthenticator {
    async fn authenticate(&self, token: &str) -> Result<MononokeIdentitySet, AuthRejection> {
        self.authenticate_at(token, Utc::now().timestamp()).await
    }
}

#[cfg(test)]
mod test {
    use std::sync::LazyLock;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use mononoke_macros::mononoke;
    use openssl::bn::BigNumContext;
    use openssl::pkey::Private;
    use openssl::sign::Signer;
    use serde_json::json;
    use tempfile::TempDir;
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    use super::*;

    const ISSUER: &str = "https://issuer.example.com";
    const NOW: i64 = 1_800_000_000;

    struct TestKey {
        kid: &'static str,
        algorithm: Algorithm,
        key: PKey<Private>,
    }

    impl TestKey {
        fn rsa(kid: &'static str, bits: u32) -> Self {
            let key = PKey::from_rsa(Rsa::generate(bits).expect("a key")).expect("a key");
            Self {
                kid,
                algorithm: Algorithm::RS256,
                key,
            }
        }

        fn ec(kid: &'static str) -> Self {
            let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).expect("a curve");
            let key = PKey::from_ec_key(EcKey::generate(&group).expect("a key")).expect("a key");
            Self {
                kid,
                algorithm: Algorithm::ES256,
                key,
            }
        }

        fn jwk(&self) -> Value {
            let encode = |bytes: Vec<u8>| URL_SAFE_NO_PAD.encode(bytes);
            match self.algorithm {
                Algorithm::RS256 => {
                    let rsa = self.key.rsa().expect("an RSA key");
                    json!({
                        "kty": "RSA",
                        "use": "sig",
                        "alg": "RS256",
                        "kid": self.kid,
                        "n": encode(rsa.n().to_vec()),
                        "e": encode(rsa.e().to_vec()),
                    })
                }
                Algorithm::ES256 => {
                    let ec = self.key.ec_key().expect("an EC key");
                    let mut ctx = BigNumContext::new().expect("a context");
                    let mut x = BigNum::new().expect("a number");
                    let mut y = BigNum::new().expect("a number");
                    ec.public_key()
                        .affine_coordinates_gfp(ec.group(), &mut x, &mut y, &mut ctx)
                        .expect("coordinates");
                    json!({
                        "kty": "EC",
                        "crv": "P-256",
                        "kid": self.kid,
                        "x": encode(x.to_vec_padded(32).expect("32 bytes")),
                        "y": encode(y.to_vec_padded(32).expect("32 bytes")),
                    })
                }
            }
        }

        fn sign(&self, message: &str) -> String {
            let mut signer = Signer::new(MessageDigest::sha256(), &self.key).expect("a signer");
            let signature = signer
                .sign_oneshot_to_vec(message.as_bytes())
                .expect("a signature");
            let signature = match self.algorithm {
                Algorithm::RS256 => signature,
                Algorithm::ES256 => {
                    let signature = EcdsaSig::from_der(&signature).expect("DER");
                    let mut raw = signature.r().to_vec_padded(32).expect("32 bytes");
                    raw.extend(signature.s().to_vec_padded(32).expect("32 bytes"));
                    raw
                }
            };
            URL_SAFE_NO_PAD.encode(signature)
        }

        /// A JWT with this key's `alg` and `kid` in its header.
        fn token(&self, claims: Value) -> String {
            self.token_with_header(
                json!({"typ": "JWT", "alg": format!("{:?}", self.algorithm), "kid": self.kid}),
                claims,
            )
        }

        fn token_with_header(&self, header: Value, claims: Value) -> String {
            let message = format!("{}.{}", encode_part(&header), encode_part(&claims));
            let signature = self.sign(&message);
            format!("{message}.{signature}")
        }
    }

    fn encode_part(value: &Value) -> String {
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(value).expect("serializable"))
    }

    static RSA: LazyLock<TestKey> = LazyLock::new(|| TestKey::rsa("rsa-1", 2048));
    static OTHER_RSA: LazyLock<TestKey> = LazyLock::new(|| TestKey::rsa("rsa-1", 2048));
    static EC: LazyLock<TestKey> = LazyLock::new(|| TestKey::ec("ec-1"));

    fn jwks(keys: &[&TestKey]) -> String {
        json!({"keys": keys.iter().map(|key| key.jwk()).collect::<Vec<_>>()}).to_string()
    }

    fn claims() -> Value {
        json!({
            "iss": ISSUER,
            "aud": "mononoke",
            "exp": NOW + 600,
            "sub": "repo:example/project",
            "email": "alice@example.com",
            "groups": ["eng", "release"],
        })
    }

    fn with(mut claims: Value, name: &str, value: Value) -> Value {
        claims[name] = value;
        claims
    }

    fn without(mut claims: Value, name: &str) -> Value {
        claims.as_object_mut().expect("an object").remove(name);
        claims
    }

    fn identities(ids: &[&str]) -> MononokeIdentitySet {
        ids.iter()
            .map(|id| id.parse::<MononokeIdentity>().expect("TYPE:data"))
            .collect()
    }

    struct Fixture {
        _dir: TempDir,
        jwks_path: PathBuf,
    }

    impl Fixture {
        fn new(keys: &[&TestKey]) -> Self {
            let dir = tempfile::tempdir().expect("temp dir");
            let jwks_path = dir.path().join("jwks.json");
            std::fs::write(&jwks_path, jwks(keys)).expect("writable");
            Self {
                _dir: dir,
                jwks_path,
            }
        }

        fn issuer(&self) -> Value {
            json!({
                "issuer": ISSUER,
                "audiences": ["mononoke", "other-audience"],
                "jwks_file": self.jwks_path,
                "identity_prefix": "",
                "identities": [
                    {"type": "USER", "claim": "email"},
                    {"type": "GROUP", "claim": "groups", "list": true},
                    {"identity": "GROUP:ci"},
                ],
            })
        }

        fn authenticator(&self) -> OidcAuthenticator {
            authenticator(json!({"issuers": [self.issuer()]}))
        }
    }

    fn try_authenticator(config: Value) -> Result<OidcAuthenticator> {
        let config: OidcConfig = serde_json::from_value(config)?;
        OidcAuthenticator::with_min_refresh_interval(&config, Duration::ZERO)
    }

    fn authenticator(config: Value) -> OidcAuthenticator {
        try_authenticator(config).expect("valid config")
    }

    async fn rejection(authenticator: &OidcAuthenticator, token: &str) -> String {
        match authenticator.authenticate_at(token, NOW).await {
            Ok(identities) => panic!("token was accepted as {identities:?}"),
            Err(AuthRejection::Invalid(reason)) => reason,
            Err(AuthRejection::Unavailable(reason)) => panic!("unavailable: {reason}"),
        }
    }

    const ALICE: &[&str] = &[
        "USER:alice@example.com",
        "GROUP:eng",
        "GROUP:release",
        "GROUP:ci",
    ];

    #[mononoke::test]
    async fn valid_tokens_map_claims_to_identities() {
        let fixture = Fixture::new(&[&RSA, &EC]);
        let authenticator = fixture.authenticator();
        for key in [&*RSA, &*EC] {
            assert_eq!(
                authenticator
                    .authenticate_at(&key.token(claims()), NOW)
                    .await,
                Ok(identities(ALICE)),
                "{:?}",
                key.algorithm
            );
        }
    }

    #[mononoke::test]
    async fn authenticate_uses_the_current_time() {
        let fixture = Fixture::new(&[&RSA]);
        let authenticator = fixture.authenticator();
        let now = Utc::now().timestamp();
        let current = RSA.token(with(claims(), "exp", json!(now + 600)));
        assert_eq!(
            authenticator.authenticate(&current).await,
            Ok(identities(ALICE))
        );
        let expired = RSA.token(with(claims(), "exp", json!(now - 600)));
        assert!(authenticator.authenticate(&expired).await.is_err());
    }

    #[mononoke::test]
    async fn token_without_a_kid_is_checked_against_every_key() {
        let fixture = Fixture::new(&[&OTHER_RSA, &RSA, &EC]);
        let authenticator = fixture.authenticator();
        let token = RSA.token_with_header(json!({"alg": "RS256"}), claims());
        assert_eq!(
            authenticator.authenticate_at(&token, NOW).await,
            Ok(identities(ALICE))
        );
    }

    #[mononoke::test]
    async fn signature_must_verify() {
        let fixture = Fixture::new(&[&RSA, &EC]);
        let authenticator = fixture.authenticator();

        // Same key id, different key.
        let forged = OTHER_RSA.token(claims());
        assert_eq!(
            rejection(&authenticator, &forged).await,
            "signature does not verify"
        );

        // Claims changed after signing.
        for key in [&*RSA, &*EC] {
            let token = key.token(claims());
            let (message, signature) = token.rsplit_once('.').expect("a JWT");
            let (header, _) = message.split_once('.').expect("a JWT");
            let tampered = format!(
                "{header}.{}.{signature}",
                encode_part(&with(claims(), "email", json!("mallory@example.com")))
            );
            assert_eq!(
                rejection(&authenticator, &tampered).await,
                "signature does not verify"
            );
            let truncated = &token[..token.len() - 4];
            assert!(authenticator.authenticate_at(truncated, NOW).await.is_err());
        }
    }

    #[mononoke::test]
    async fn only_configured_algorithms_and_matching_keys_are_used() {
        let fixture = Fixture::new(&[&RSA, &EC]);
        let authenticator = fixture.authenticator();
        let not_accepted = "token is signed with an algorithm that is not accepted";

        let unsigned = format!(
            "{}.{}.",
            encode_part(&json!({"alg": "none"})),
            encode_part(&claims())
        );
        assert_eq!(rejection(&authenticator, &unsigned).await, not_accepted);

        // The classic confusion: an HMAC "signature" keyed with a public key.
        let hmac = RSA.token_with_header(json!({"alg": "HS256", "kid": "rsa-1"}), claims());
        assert_eq!(rejection(&authenticator, &hmac).await, not_accepted);

        // A key is only used for the algorithm of its type.
        let mismatched = RSA.token_with_header(json!({"alg": "ES256", "kid": "rsa-1"}), claims());
        assert!(
            authenticator
                .authenticate_at(&mismatched, NOW)
                .await
                .is_err()
        );

        let mut issuer = fixture.issuer();
        issuer["algorithms"] = json!(["ES256"]);
        let es256_only = super::test::authenticator(json!({"issuers": [issuer]}));
        assert_eq!(
            rejection(&es256_only, &RSA.token(claims())).await,
            not_accepted
        );
        assert!(
            es256_only
                .authenticate_at(&EC.token(claims()), NOW)
                .await
                .is_ok()
        );
    }

    #[mononoke::test]
    async fn critical_headers_are_refused() {
        let fixture = Fixture::new(&[&RSA]);
        let token = RSA.token_with_header(
            json!({"alg": "RS256", "kid": "rsa-1", "crit": ["exp"]}),
            claims(),
        );
        assert!(
            rejection(&fixture.authenticator(), &token)
                .await
                .contains("critical")
        );
    }

    #[mononoke::test]
    async fn issuer_must_be_configured() {
        let fixture = Fixture::new(&[&RSA]);
        let authenticator = fixture.authenticator();
        for claims in [
            with(claims(), "iss", json!("https://evil.example.com")),
            with(claims(), "iss", json!(42)),
            without(claims(), "iss"),
        ] {
            assert_eq!(
                rejection(&authenticator, &RSA.token(claims)).await,
                "token is not from a configured issuer"
            );
        }
    }

    #[mononoke::test]
    async fn audience_must_be_accepted() {
        let fixture = Fixture::new(&[&RSA]);
        let authenticator = fixture.authenticator();
        for audience in [json!("other-audience"), json!(["x", "mononoke"])] {
            let token = RSA.token(with(claims(), "aud", audience));
            assert!(authenticator.authenticate_at(&token, NOW).await.is_ok());
        }
        for claims in [
            with(claims(), "aud", json!("someone-else")),
            with(claims(), "aud", json!(["x", "y"])),
            with(claims(), "aud", json!([])),
            without(claims(), "aud"),
        ] {
            assert_eq!(
                rejection(&authenticator, &RSA.token(claims)).await,
                "token is for another audience"
            );
        }
    }

    #[mononoke::test]
    async fn expiry_and_not_before_are_enforced() {
        let fixture = Fixture::new(&[&RSA]);
        let authenticator = fixture.authenticator();
        let at = |name: &str, time: i64| RSA.token(with(claims(), name, json!(time)));

        assert!(
            authenticator
                .authenticate_at(&at("exp", NOW + 1), NOW)
                .await
                .is_ok()
        );
        assert!(
            authenticator
                .authenticate_at(&at("exp", NOW - LEEWAY_SECS + 1), NOW)
                .await
                .is_ok(),
            "within the leeway"
        );
        assert_eq!(
            rejection(&authenticator, &at("exp", NOW - LEEWAY_SECS)).await,
            "token has expired"
        );
        assert_eq!(
            rejection(&authenticator, &RSA.token(without(claims(), "exp"))).await,
            "token has no exp claim"
        );
        let fractional = RSA.token(with(claims(), "exp", json!(NOW as f64 + 600.5)));
        assert!(
            authenticator
                .authenticate_at(&fractional, NOW)
                .await
                .is_ok()
        );

        assert!(
            authenticator
                .authenticate_at(&at("nbf", NOW + LEEWAY_SECS), NOW)
                .await
                .is_ok(),
            "within the leeway"
        );
        assert_eq!(
            rejection(&authenticator, &at("nbf", NOW + LEEWAY_SECS + 1)).await,
            "token is not valid yet"
        );
    }

    #[mononoke::test]
    async fn required_claims_must_match() {
        let fixture = Fixture::new(&[&RSA]);
        let mut issuer = fixture.issuer();
        issuer["required_claims"] = json!({"repository_owner": "example", "protected": true});
        let authenticator = authenticator(json!({"issuers": [issuer]}));

        let matching = with(
            with(claims(), "repository_owner", json!("example")),
            "protected",
            json!(true),
        );
        assert!(
            authenticator
                .authenticate_at(&RSA.token(matching.clone()), NOW)
                .await
                .is_ok()
        );
        for claims in [
            with(matching.clone(), "repository_owner", json!("someone-else")),
            with(matching.clone(), "protected", json!("true")),
            without(matching, "protected"),
        ] {
            assert!(
                rejection(&authenticator, &RSA.token(claims))
                    .await
                    .contains("is not the required value")
            );
        }
    }

    #[mononoke::test]
    async fn claims_that_do_not_map_are_refused() {
        let fixture = Fixture::new(&[&RSA]);
        let authenticator = fixture.authenticator();

        // An absent claim adds nothing.
        let token = RSA.token(without(claims(), "groups"));
        assert_eq!(
            authenticator.authenticate_at(&token, NOW).await,
            Ok(identities(&["USER:alice@example.com", "GROUP:ci"]))
        );

        for (claim, value) in [
            ("email", json!(42)),
            ("email", json!("")),
            ("email", json!({"address": "alice@example.com"})),
            // One name is expected: a list of them is not several users.
            ("email", json!(["mallory@example.com", "alice@example.com"])),
            ("email", json!(["alice@example.com"])),
            ("email", json!("alice@example.com\nUSER:root")),
            ("email", json!("a".repeat(MAX_IDENTITY_BYTES + 1))),
            ("groups", json!(["eng", 7])),
            ("groups", json!([""])),
            ("groups", json!("eng")),
            ("groups", json!(["eng\u{0}"])),
        ] {
            let token = RSA.token(with(claims(), claim, value.clone()));
            assert!(
                rejection(&authenticator, &token).await.contains(claim),
                "{claim}: {value}"
            );
        }

        let mut issuer = fixture.issuer();
        issuer["identities"] = json!([{"type": "USER", "claim": "preferred_username"}]);
        let unmapped = super::test::authenticator(json!({"issuers": [issuer]}));
        assert_eq!(
            rejection(&unmapped, &RSA.token(claims())).await,
            "token maps to no identities"
        );
    }

    #[mononoke::test]
    async fn identity_prefix_keeps_an_issuer_in_its_own_namespace() {
        let fixture = Fixture::new(&[&RSA]);
        let mut issuer = fixture.issuer();
        issuer["identity_prefix"] = json!("ci:");
        let authenticator = authenticator(json!({"issuers": [issuer]}));
        assert_eq!(
            authenticator
                .authenticate_at(&RSA.token(claims()), NOW)
                .await,
            Ok(identities(&[
                "USER:ci:alice@example.com",
                "GROUP:ci:eng",
                "GROUP:ci:release",
                // Fixed identities are the operator's own words.
                "GROUP:ci",
            ]))
        );

        // The longest identity counts the prefix.
        let long = "a".repeat(MAX_IDENTITY_BYTES - 2);
        let token = RSA.token(with(claims(), "email", json!(long)));
        assert!(rejection(&authenticator, &token).await.contains("email"));
    }

    #[mononoke::test]
    async fn tokens_that_expire_too_far_ahead_are_refused() {
        let fixture = Fixture::new(&[&RSA]);
        let authenticator = fixture.authenticator();
        let default_limit = DEFAULT_MAX_TOKEN_LIFETIME_SECS as i64 + LEEWAY_SECS;
        let expiring = |exp: Value| RSA.token(with(claims(), "exp", exp));
        let too_far = "token expires too far in the future";

        assert!(
            authenticator
                .authenticate_at(&expiring(json!(NOW + default_limit)), NOW)
                .await
                .is_ok()
        );
        for exp in [
            json!(NOW + default_limit + 1),
            json!(NOW + 10 * 365 * 86400),
            json!(1e30),
            json!(i64::MAX),
        ] {
            assert_eq!(
                rejection(&authenticator, &expiring(exp.clone())).await,
                too_far,
                "{exp}"
            );
        }

        let mut issuer = fixture.issuer();
        issuer["max_token_lifetime_secs"] = json!(300);
        let short_lived = super::test::authenticator(json!({"issuers": [issuer]}));
        assert!(
            short_lived
                .authenticate_at(&expiring(json!(NOW + 300)), NOW)
                .await
                .is_ok()
        );
        assert_eq!(
            rejection(&short_lived, &expiring(json!(NOW + 600))).await,
            too_far
        );
    }

    #[mononoke::test]
    async fn keys_that_cannot_be_refreshed_are_used_only_up_to_their_maximum_age() {
        let fixture = Fixture::new(&[&RSA]);
        let mut authenticator = fixture.authenticator();
        let keys = &mut authenticator.issuers[0].keys;
        keys.refresh_age = Duration::ZERO;
        keys.max_age = Duration::from_millis(200);
        let token = RSA.token(claims());
        assert!(authenticator.authenticate_at(&token, NOW).await.is_ok());

        // The keys cannot be loaded again: the ones on hand stay in use.
        std::fs::remove_file(&fixture.jwks_path).expect("removable");
        assert!(authenticator.authenticate_at(&token, NOW).await.is_ok());

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(matches!(
            authenticator.authenticate_at(&token, NOW).await,
            Err(AuthRejection::Unavailable(_))
        ));

        std::fs::write(&fixture.jwks_path, jwks(&[&RSA])).expect("writable");
        assert!(authenticator.authenticate_at(&token, NOW).await.is_ok());
    }

    #[mononoke::test]
    async fn strings_that_are_not_jwts_are_refused() {
        let fixture = Fixture::new(&[&RSA]);
        let authenticator = fixture.authenticator();
        let token = RSA.token(claims());
        for token in [
            "",
            "abc",
            "mnk_0123456789",
            "a.b",
            "!!!.???.***",
            &format!("{token}.extra"),
            &format!("x{token}"),
            &format!("{}.e30.sig", encode_part(&json!("not an object"))),
        ] {
            assert_eq!(
                rejection(&authenticator, token).await,
                "not a JWT",
                "{token}"
            );
        }
    }

    #[mononoke::test]
    async fn rotated_key_is_picked_up_from_the_file() {
        let fixture = Fixture::new(&[&RSA]);
        let authenticator = fixture.authenticator();
        let token = EC.token(claims());
        assert_eq!(
            rejection(&authenticator, &token).await,
            "the issuer has no ES256 key 'ec-1'"
        );

        std::fs::write(&fixture.jwks_path, jwks(&[&EC])).expect("writable");
        assert!(authenticator.authenticate_at(&token, NOW).await.is_ok());
        assert_eq!(
            rejection(&authenticator, &RSA.token(claims())).await,
            "the issuer has no RS256 key 'rsa-1'",
            "a key removed from the file is no longer trusted"
        );

        // A file that breaks later leaves the keys loaded from it in use.
        std::fs::write(&fixture.jwks_path, "not json").expect("writable");
        assert!(authenticator.authenticate_at(&token, NOW).await.is_ok());
        assert!(
            authenticator
                .authenticate_at(&RSA.token(claims()), NOW)
                .await
                .is_err()
        );
    }

    #[mononoke::test]
    async fn unknown_key_ids_do_not_reload_keys_more_than_the_minimum_interval() {
        let fixture = Fixture::new(&[&RSA]);
        let config: OidcConfig =
            serde_json::from_value(json!({"issuers": [fixture.issuer()]})).expect("valid");
        let authenticator =
            OidcAuthenticator::with_min_refresh_interval(&config, Duration::from_secs(3600))
                .expect("valid config");
        std::fs::write(&fixture.jwks_path, jwks(&[&EC])).expect("writable");
        assert_eq!(
            rejection(&authenticator, &EC.token(claims())).await,
            "the issuer has no ES256 key 'ec-1'"
        );
        assert!(
            authenticator
                .authenticate_at(&RSA.token(claims()), NOW)
                .await
                .is_ok()
        );
    }

    /// Serves `body` to every HTTP request, counting them.
    async fn serve(listener: TcpListener, body: Arc<Mutex<String>>, requests: Arc<AtomicUsize>) {
        loop {
            let (mut socket, _) = listener.accept().await.expect("a connection");
            let body = body.lock().expect("not poisoned").clone();
            requests.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match socket.read(&mut buffer).await {
                        Ok(read) if read > 0 => request.extend_from_slice(&buffer[..read]),
                        _ => return,
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    }

    fn url_issuer(port: u16) -> Value {
        json!({
            "issuer": ISSUER,
            "audiences": ["mononoke"],
            "jwks_url": format!("http://127.0.0.1:{port}/jwks.json"),
            "identity_prefix": "",
            "identities": [{"type": "USER", "claim": "email"}],
        })
    }

    #[mononoke::test]
    async fn keys_are_fetched_from_a_url_and_cached() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let port = listener.local_addr().expect("an address").port();
        let body = Arc::new(Mutex::new(jwks(&[&RSA])));
        let requests = Arc::new(AtomicUsize::new(0));
        let server = tokio::spawn(serve(listener, body.clone(), requests.clone()));

        let authenticator = authenticator(json!({"issuers": [url_issuer(port)]}));
        assert_eq!(
            requests.load(Ordering::SeqCst),
            0,
            "keys are fetched on demand"
        );
        for _ in 0..3 {
            assert_eq!(
                authenticator
                    .authenticate_at(&RSA.token(claims()), NOW)
                    .await,
                Ok(identities(&["USER:alice@example.com"]))
            );
        }
        assert_eq!(requests.load(Ordering::SeqCst), 1, "and then cached");

        // A token signed with a key that is not cached fetches them again.
        *body.lock().expect("not poisoned") = jwks(&[&RSA, &EC]);
        assert!(
            authenticator
                .authenticate_at(&EC.token(claims()), NOW)
                .await
                .is_ok()
        );
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[mononoke::test]
    async fn keys_that_cannot_be_fetched_make_the_authenticator_unavailable() {
        // A port nothing listens on.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let port = listener.local_addr().expect("an address").port();
        drop(listener);

        let authenticator = authenticator(json!({"issuers": [url_issuer(port)]}));
        assert!(matches!(
            authenticator
                .authenticate_at(&RSA.token(claims()), NOW)
                .await,
            Err(AuthRejection::Unavailable(_))
        ));
        // Tokens that fail before their signature is checked are still invalid.
        assert_eq!(rejection(&authenticator, "abc").await, "not a JWT");
    }

    #[mononoke::test]
    fn jwks_keeps_only_usable_signing_keys() {
        let mut rsa_for_encryption = RSA.jwk();
        rsa_for_encryption["use"] = json!("enc");
        rsa_for_encryption["kid"] = json!("enc-1");
        let mut rsa_for_another_algorithm = RSA.jwk();
        rsa_for_another_algorithm["alg"] = json!("PS256");
        rsa_for_another_algorithm["kid"] = json!("ps-1");
        let content = json!({"keys": [
            rsa_for_encryption,
            rsa_for_another_algorithm,
            {"kty": "oct", "k": "c2VjcmV0", "kid": "hmac-1"},
            {"kty": "EC", "crv": "P-384", "x": "AA", "y": "AA", "kid": "p384-1"},
            {"kty": 7},
            EC.jwk(),
        ]})
        .to_string();
        let keys = KeySet::parse(content.as_bytes()).expect("a usable key");
        assert_eq!(keys.keys.len(), 1);
        assert!(keys.has_kid("ec-1"));

        let parse_error = |content: Value| match KeySet::parse(content.to_string().as_bytes()) {
            Ok(_) => panic!("{content} should not parse"),
            Err(e) => format!("{e:#}"),
        };
        assert!(parse_error(json!({"keys": []})).contains("no RS256 or ES256 signing key"));
        assert!(parse_error(json!({})).contains("Not a JWKS"));
        assert!(
            parse_error(json!({"keys": [TestKey::rsa("weak", 1024).jwk()]}))
                .contains("shorter than 2048 bits")
        );
        let mut off_curve = EC.jwk();
        off_curve["y"] = off_curve["x"].clone();
        assert!(parse_error(json!({"keys": [off_curve]})).contains("Invalid key 0"));
        let mut incomplete = RSA.jwk();
        incomplete.as_object_mut().expect("an object").remove("n");
        assert!(parse_error(json!({"keys": [incomplete]})).contains("JWK has no n"));
    }

    #[mononoke::test]
    fn invalid_configs_are_refused() {
        let fixture = Fixture::new(&[&RSA]);
        let error = |edit: &dyn Fn(&mut Value)| {
            let mut issuer = fixture.issuer();
            edit(&mut issuer);
            match try_authenticator(json!({"issuers": [issuer]})) {
                Ok(_) => panic!("config should be refused"),
                Err(e) => format!("{e:#}"),
            }
        };
        let remove = |issuer: &mut Value, name: &str| {
            issuer.as_object_mut().expect("an object").remove(name);
        };

        assert!(try_authenticator(json!({"issuers": []})).is_err());
        assert!(
            try_authenticator(json!({"issuers": [fixture.issuer(), fixture.issuer()]})).is_err(),
            "an issuer listed twice"
        );
        assert!(error(&|issuer| issuer["audience"] = json!("mononoke")).contains("audience"));
        assert!(error(&|issuer| issuer["audiences"] = json!([])).contains("audiences is empty"));
        assert!(error(&|issuer| issuer["identities"] = json!([])).contains("identities is empty"));
        assert!(error(&|issuer| issuer["algorithms"] = json!(["HS256"])).contains("HS256"));
        assert!(error(&|issuer| remove(issuer, "jwks_file")).contains("exactly one of"));
        assert!(
            error(&|issuer| issuer["jwks_url"] = json!("https://issuer.example.com/jwks"))
                .contains("exactly one of")
        );
        assert!(
            error(&|issuer| issuer["jwks_file"] = json!("/nonexistent/jwks.json"))
                .contains("Failed to read")
        );
        assert!(
            error(&|issuer| {
                remove(issuer, "jwks_file");
                issuer["jwks_url"] = json!("http://issuer.example.com/jwks");
            })
            .contains("must be an https URL")
        );
        assert!(
            error(&|issuer| remove(issuer, "identity_prefix")).contains("identity_prefix"),
            "a prefix, even an empty one, has to be chosen"
        );
        assert!(
            error(&|issuer| issuer["identity_prefix"] = json!("ci\n")).contains("identity_prefix")
        );
        assert!(
            error(&|issuer| {
                issuer["jwks_refresh_secs"] = json!(600);
                issuer["jwks_max_age_secs"] = json!(599);
            })
            .contains("jwks_max_age_secs")
        );
        assert!(
            error(&|issuer| issuer["max_token_lifetime_secs"] = json!(0))
                .contains("max_token_lifetime_secs")
        );
        for mapping in [
            json!({"type": "USER"}),
            json!({"claim": "email"}),
            json!({"type": "USER", "claim": "email", "identity": "USER:alice"}),
            json!({"type": "", "claim": "email"}),
            json!({"identity": "USER:"}),
            json!({"identity": "GROUP:ci", "list": true}),
            json!({}),
        ] {
            assert!(
                error(&|issuer| issuer["identities"] = json!([mapping])).contains("Invalid issuer"),
                "{mapping}"
            );
        }
    }

    #[mononoke::test]
    fn config_file_is_loaded() {
        let fixture = Fixture::new(&[&RSA]);
        let path = fixture.jwks_path.with_file_name("oidc.json");
        std::fs::write(&path, json!({"issuers": [fixture.issuer()]}).to_string())
            .expect("writable");
        assert!(OidcAuthenticator::from_config_file(&path).is_ok());
        std::fs::write(&path, "{}").expect("writable");
        assert!(OidcAuthenticator::from_config_file(&path).is_err());
        assert!(
            OidcAuthenticator::from_config_file(fixture.jwks_path.with_file_name("missing.json"))
                .is_err()
        );
    }
}
