/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::net::IpAddr;
use std::net::SocketAddr;

use cats::try_get_cats_idents;
use cats_constants::X_FORWARDED_CATS_HEADER;
use clientinfo::CLIENT_INFO_HEADER;
use clientinfo::ClientEntryPoint;
use clientinfo::ClientInfo;
use fbinit::FacebookInit;
use gotham::handler::IntoBody as _;
use gotham::helpers::http::Body;
use gotham::state::FromState;
use gotham::state::State;
use gotham::state::client_addr;
use gotham_derive::StateData;
use http::Response;
use http::StatusCode;
use http::Uri;
use http::header::AUTHORIZATION;
use http::header::CONTENT_TYPE;
use http::header::HeaderMap;
use http::header::HeaderValue;
use metaconfig_types::Identity;
use metadata::Metadata;
use percent_encoding::percent_decode;
use permission_checker::MononokeIdentity;
use permission_checker::MononokeIdentitySet;
use permission_checker::merge_identity_sets;
use token_auth::AuthFailure;
use token_auth::TokenAuth;
use tracing::error;

use super::Middleware;
use crate::socket_data::TlsCertificateIdentities;

const INGRESS_LEAF_CERT_HEADER: &str = "X-Amzn-Mtls-Clientcert-Leaf";
const ENCODED_CLIENT_IDENTITY: &str = "x-fb-validated-client-encoded-identity";
const CLIENT_IP: &str = "tfb-orig-client-ip";
const CLIENT_PORT: &str = "tfb-orig-client-port";
const HEADER_REVPROXY_REGION: &str = "x-fb-revproxy-region";
const FETCH_CAUSE_HEADER: &str = "X-Fetch-Cause";
const FETCH_FROM_CAS_ATTEMPTED_HEADER: &str = "X-Fetch-From-CAS-Attempted";
/// Paths that need no credentials under token login.
const UNAUTHENTICATED_PATHS: &[&str] = &["/health_check", "/proxygen/health_check"];

/// How requests are authenticated, other than by a TLS client certificate.
#[derive(Clone, Default)]
pub struct RequestAuth {
    /// Token login. When set, a request needs a valid token or a verified
    /// client certificate, and no identity is taken from request headers.
    /// A request that has a token has the token's identities and no
    /// others: a certificate on its connection adds nothing.
    pub token_auth: Option<TokenAuth>,
    /// The operator's opt-in to take the identity from the client
    /// certificate a proxy forwards in a request header, which nothing
    /// verifies. Open-source builds need it; it has no effect on a server
    /// that verifies client certificates itself.
    pub trust_client_cert_header: bool,
}

/// A request as token login sees it.
enum TokenLoginRequest {
    /// A path that needs no credentials.
    HealthCheck,
    Login {
        authorization: Vec<HeaderValue>,
        client: Option<IpAddr>,
    },
}

/// What token login makes of a request.
enum TokenLogin<'a> {
    /// Token login is off, or the path needs no credentials.
    NotApplied,
    /// The request has no `Authorization` header.
    NoCredentials(&'a TokenAuth),
    Authenticated(MononokeIdentitySet),
}

#[derive(StateData, Default)]
pub struct MetadataState(Metadata);

impl MetadataState {
    pub fn metadata(&self) -> &Metadata {
        &self.0
    }
}

pub struct MetadataMiddleware {
    fb: FacebookInit,
    internal_identity: Option<Identity>,
    entry_point: ClientEntryPoint,
    mtls_disabled: bool,
    requires_client_info: bool,
    request_auth: RequestAuth,
}

impl MetadataMiddleware {
    pub fn new(
        fb: FacebookInit,
        internal_identity: Option<Identity>,
        entry_point: ClientEntryPoint,
        mtls_disabled: bool,
        requires_client_info: bool,
    ) -> Self {
        Self {
            fb,
            internal_identity,
            entry_point,
            mtls_disabled,
            requires_client_info,
            request_auth: RequestAuth::default(),
        }
    }

    pub fn with_request_auth(mut self, request_auth: RequestAuth) -> Self {
        self.request_auth = request_auth;
        self
    }

    /// Whether the identity is taken from the client certificate header:
    /// for a server behind a proxy that verifies client certificates and
    /// sets the header.
    fn trusts_client_cert_header(&self) -> bool {
        self.mtls_disabled
            && self.request_auth.token_auth.is_none()
            && (cfg!(fbcode_build) || self.request_auth.trust_client_cert_header)
    }

    /// What token login needs of the request, if token login is on.
    fn token_login_request(&self, state: &State) -> Option<(&TokenAuth, TokenLoginRequest)> {
        let token_auth = self.request_auth.token_auth.as_ref()?;
        if is_unauthenticated_path(state) {
            return Some((token_auth, TokenLoginRequest::HealthCheck));
        }
        let authorization = HeaderMap::try_borrow_from(state)
            .map(|headers| headers.get_all(AUTHORIZATION).iter().cloned().collect())
            .unwrap_or_default();
        // The peer, not an address a header claims: failed logins are
        // counted by it.
        let client = client_addr(state).map(|addr| addr.ip());
        Some((
            token_auth,
            TokenLoginRequest::Login {
                authorization,
                client,
            },
        ))
    }

    fn extract_client_identities(
        &self,
        tls_certificate_identities: TlsCertificateIdentities,
        headers: &HeaderMap,
    ) -> Option<MononokeIdentitySet> {
        match tls_certificate_identities {
            TlsCertificateIdentities::TrustedProxy(idents) => {
                match request_identities_from_headers(headers) {
                    Some(identities_from_headers) => Some(identities_from_headers),
                    None => Some(idents),
                }
            }
            TlsCertificateIdentities::Authenticated(idents) => Some(idents),
        }
    }

    fn require_client_info(&self, state: &State) -> bool {
        if !self.requires_client_info {
            return false;
        }
        let is_health_check =
            Uri::try_borrow_from(state).is_some_and(|uri| uri.path().ends_with("/health_check"));
        !is_health_check
    }
}

fn is_unauthenticated_path(state: &State) -> bool {
    Uri::try_borrow_from(state).is_some_and(|uri| UNAUTHENTICATED_PATHS.contains(&uri.path()))
}

fn auth_failure_response(failure: &AuthFailure) -> Response<Body> {
    let mut response = Response::builder()
        .status(failure.status())
        .header(CONTENT_TYPE, "text/plain; charset=utf-8");
    for (name, value) in failure.headers() {
        response = response.header(name, value);
    }
    response
        .body(format!("{}\n", failure.message()).into_body())
        .expect("Couldn't build http response")
}

fn request_ip_from_headers(headers: &HeaderMap) -> Option<IpAddr> {
    let header = headers.get(CLIENT_IP)?;
    let header = header.to_str().ok()?;
    let ip = header.parse().ok()?;
    Some(ip)
}

fn request_port_from_headers(headers: &HeaderMap) -> Option<u16> {
    let header = headers.get(CLIENT_PORT)?;
    let header = header.to_str().ok()?;
    let ip = header.parse().ok()?;
    Some(ip)
}

fn revproxy_region_from_headers(headers: &HeaderMap) -> Option<String> {
    let header = headers.get(HEADER_REVPROXY_REGION)?;
    let header = header.to_str().ok()?;
    let region = header.parse().ok()?;
    Some(region)
}

fn request_identities_from_headers(headers: &HeaderMap) -> Option<MononokeIdentitySet> {
    let encoded_identities = headers.get(ENCODED_CLIENT_IDENTITY)?;
    let json_identities = percent_decode(encoded_identities.as_bytes())
        .decode_utf8()
        .ok()?;
    MononokeIdentity::try_from_json_encoded(&json_identities).ok()
}

pub fn ingress_request_identities_from_headers(headers: &HeaderMap) -> Option<MononokeIdentitySet> {
    let encoded_cert = headers.get(INGRESS_LEAF_CERT_HEADER)?;
    let cert = openssl::x509::X509::from_pem(
        &percent_decode(encoded_cert.as_bytes()).collect::<Vec<u8>>(),
    )
    .ok()?;
    MononokeIdentity::try_from_x509(&cert).ok()
}

#[async_trait::async_trait]
impl Middleware for MetadataMiddleware {
    async fn inbound(&self, state: &mut State) -> Option<Response<Body>> {
        let cert_idents = TlsCertificateIdentities::try_take_from(state);
        let mut metadata = Metadata::default();

        let token_login = match self.token_login_request(state) {
            None => TokenLogin::NotApplied,
            // A server that can accept no token is not ready to serve.
            Some((token_auth, TokenLoginRequest::HealthCheck)) => match token_auth.health().await {
                Ok(()) => TokenLogin::NotApplied,
                Err(failure) => return Some(auth_failure_response(&failure)),
            },
            Some((
                token_auth,
                TokenLoginRequest::Login {
                    authorization,
                    client,
                },
            )) => {
                match token_auth.authenticate(&authorization, client).await {
                    Ok(Some(identities)) => TokenLogin::Authenticated(identities),
                    Ok(None) if HeaderMap::try_borrow_from(state).is_some() => {
                        TokenLogin::NoCredentials(token_auth)
                    }
                    // Without headers no identities are worked out below.
                    Ok(None) => {
                        return Some(auth_failure_response(&token_auth.missing_credentials()));
                    }
                    Err(failure) => return Some(auth_failure_response(&failure)),
                }
            }
        };

        if let Some(headers) = HeaderMap::try_borrow_from(state) {
            metadata = metadata
                .set_client_ip(request_ip_from_headers(headers))
                .set_client_port(request_port_from_headers(headers));

            if let Some(revproxy_region) = revproxy_region_from_headers(headers) {
                metadata.add_revproxy_region(revproxy_region);
            }
            if let Some(vi_cats) = headers
                .get(X_FORWARDED_CATS_HEADER)
                .and_then(|x| x.to_str().ok())
                .map(|x| x.to_string())
            {
                metadata.add_raw_encoded_cats(vi_cats);
            }

            let maybe_identities = if self.mtls_disabled {
                if self.trusts_client_cert_header() {
                    ingress_request_identities_from_headers(headers)
                } else {
                    None
                }
            } else {
                let maybe_cat_idents = self
                    .internal_identity
                    .as_ref()
                    .and_then(|identity| try_get_cats_idents(self.fb, headers, identity));

                let maybe_tls_or_proxied_idents: Option<MononokeIdentitySet> =
                    cert_idents.and_then(|x| self.extract_client_identities(x, headers));

                match (maybe_cat_idents, maybe_tls_or_proxied_idents) {
                    (None, None) => None,
                    (Some(cat_idents), Some(tls_or_proxied_idents)) => {
                        if justknobs::eval(
                            "scm/mononoke:enable_merge_identity_set_attributes",
                            None,
                            None,
                        ) {
                            Some(merge_identity_sets(cat_idents, tls_or_proxied_idents))
                        } else {
                            Some(cat_idents.union(&tls_or_proxied_idents).cloned().collect())
                        }
                    }
                    (Some(cat_idents), None) => Some(cat_idents),
                    (None, Some(tls_or_proxied_idents)) => Some(tls_or_proxied_idents),
                }
            };
            let maybe_identities = match token_login {
                TokenLogin::NotApplied => maybe_identities,
                TokenLogin::Authenticated(identities) => Some(identities),
                // A verified client certificate is a credential too.
                TokenLogin::NoCredentials(token_auth) => {
                    match maybe_identities.filter(|identities| !identities.is_empty()) {
                        Some(identities) => Some(identities),
                        None => {
                            return Some(auth_failure_response(&token_auth.missing_credentials()));
                        }
                    }
                }
            };
            if let Some(identities) = maybe_identities {
                metadata = metadata.set_identities(identities)
            }
            let client_info: Option<ClientInfo> = headers
                .get(CLIENT_INFO_HEADER)
                .and_then(|h| h.to_str().ok())
                .and_then(|ci| serde_json::from_str(ci).ok());

            if client_info.is_none() && self.require_client_info(state) {
                let msg = format!(
                    "Error: {CLIENT_INFO_HEADER} header not provided or wrong format (expected json)."
                );
                error!("{}", &msg,);
                let response = Response::builder()
                    .status(StatusCode::UNAUTHORIZED)
                    .body(format!("{{\"message:\"{msg}\"}}").into_body())
                    .expect("Couldn't build http response");
                return Some(response);
            }

            let client_info = client_info
                .unwrap_or_else(|| ClientInfo::default_with_entry_point(self.entry_point.clone()));
            metadata.add_client_info(client_info);

            metadata.update_client_untrusted(
                metadata::security::is_client_untrusted(|h| {
                    Ok(headers
                        .get(h)
                        .map(|h| h.to_str().map(|s| s.to_owned()))
                        .transpose()?)
                })
                .unwrap_or_default(),
            );

            let request_cause: Option<String> = headers
                .get(FETCH_CAUSE_HEADER)
                .and_then(|h| h.to_str().map(|s| s.to_owned()).ok());

            metadata = metadata.set_fetch_cause(request_cause);

            metadata = metadata.set_fetch_from_cas_attempted(
                headers.get(FETCH_FROM_CAS_ATTEMPTED_HEADER).is_some(),
            );

            let user_agent: Option<String> = headers
                .get(http::header::USER_AGENT)
                .and_then(|h| h.to_str().ok())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_owned());
            metadata = metadata.set_user_agent(user_agent);
        }

        // For the IP, we can fallback to the peer IP
        if metadata.client_ip().is_none() {
            let client_addr = client_addr(state);

            metadata = metadata
                .set_client_ip(client_addr.as_ref().map(SocketAddr::ip))
                .set_client_port(client_addr.as_ref().map(SocketAddr::port));
        }

        state.put(MetadataState(metadata));

        None
    }
}

#[cfg(test)]
mod test {
    use std::sync::Arc;

    use async_trait::async_trait;
    use http::Request;
    use http::header::RETRY_AFTER;
    use http::header::WWW_AUTHENTICATE;
    use mononoke_macros::mononoke;
    use openssl::asn1::Asn1Time;
    use openssl::ec::EcGroup;
    use openssl::ec::EcKey;
    use openssl::hash::MessageDigest;
    use openssl::nid::Nid;
    use openssl::pkey::PKey;
    use openssl::x509::X509Builder;
    use openssl::x509::X509NameBuilder;
    use percent_encoding::NON_ALPHANUMERIC;
    use percent_encoding::utf8_percent_encode;
    use token_auth::AuthRejection;
    use token_auth::FailedLoginLimit;
    use token_auth::TokenAuthenticator;

    use super::*;

    const ALICE_BEARER: &str = "Bearer alice-token";
    // "git:alice-token"
    const ALICE_BASIC: &str = "Basic Z2l0OmFsaWNlLXRva2Vu";
    const BASIC_CHALLENGE: &str = "Basic realm=\"Mononoke\", charset=\"UTF-8\"";
    const BEARER_CHALLENGE: &str = "Bearer realm=\"Mononoke\", error=\"invalid_token\"";

    struct TestAuthenticator;

    #[async_trait]
    impl TokenAuthenticator for TestAuthenticator {
        async fn authenticate(&self, token: &str) -> Result<MononokeIdentitySet, AuthRejection> {
            match token {
                "alice-token" => Ok(identities(&["USER:alice", "GROUP:eng"])),
                "unavailable" => Err(AuthRejection::Unavailable("no keys".to_string())),
                _ => Err(AuthRejection::Invalid("unknown token".to_string())),
            }
        }
    }

    fn identities(ids: &[&str]) -> MononokeIdentitySet {
        ids.iter()
            .map(|id| id.parse::<MononokeIdentity>().expect("TYPE:data"))
            .collect()
    }

    fn token_login() -> RequestAuth {
        RequestAuth {
            token_auth: Some(
                TokenAuth::new(Arc::new(TestAuthenticator), "Mononoke").expect("valid realm"),
            ),
            trust_client_cert_header: false,
        }
    }

    fn middleware(fb: FacebookInit, request_auth: RequestAuth) -> MetadataMiddleware {
        MetadataMiddleware::new(fb, None, ClientEntryPoint::MononokeGitServer, false, false)
            .with_request_auth(request_auth)
    }

    fn request(path: &str, headers: &[(&str, &str)]) -> State {
        let mut request = Request::get(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::default()).expect("valid request");
        State::from_request(request, "127.0.0.1:1234".parse().expect("an address"))
    }

    fn with_client_cert(mut state: State, ids: &[&str]) -> State {
        state.put(TlsCertificateIdentities::Authenticated(identities(ids)));
        state
    }

    /// The identities a request is given, or the response that refuses it.
    async fn run(
        middleware: &MetadataMiddleware,
        mut state: State,
    ) -> Result<MononokeIdentitySet, Response<Body>> {
        match middleware.inbound(&mut state).await {
            Some(response) => {
                assert!(
                    MetadataState::try_borrow_from(&state).is_none(),
                    "a refused request gets no metadata"
                );
                Err(response)
            }
            None => Ok(MetadataState::borrow_from(&state)
                .metadata()
                .identities()
                .clone()),
        }
    }

    fn challenges(response: &Response<Body>) -> Vec<&str> {
        response
            .headers()
            .get_all(WWW_AUTHENTICATE)
            .iter()
            .map(|value| value.to_str().expect("ASCII"))
            .collect()
    }

    async fn refused(middleware: &MetadataMiddleware, state: State) -> Response<Body> {
        match run(middleware, state).await {
            Ok(identities) => panic!("request was let through as {identities:?}"),
            Err(response) => response,
        }
    }

    async fn allowed(middleware: &MetadataMiddleware, state: State) -> MononokeIdentitySet {
        match run(middleware, state).await {
            Ok(identities) => identities,
            Err(response) => panic!("request was refused with {}", response.status()),
        }
    }

    fn client_cert_header(common_name: &str) -> String {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).expect("a curve");
        let key = PKey::from_ec_key(EcKey::generate(&group).expect("a key")).expect("a key");
        let mut name = X509NameBuilder::new().expect("a name");
        name.append_entry_by_nid(Nid::COMMONNAME, common_name)
            .expect("a name");
        let name = name.build();
        let mut cert = X509Builder::new().expect("a certificate");
        cert.set_subject_name(&name).expect("a certificate");
        cert.set_issuer_name(&name).expect("a certificate");
        cert.set_pubkey(&key).expect("a certificate");
        cert.set_not_before(&Asn1Time::days_from_now(0).expect("a time"))
            .expect("a certificate");
        cert.set_not_after(&Asn1Time::days_from_now(1).expect("a time"))
            .expect("a certificate");
        cert.sign(&key, MessageDigest::sha256())
            .expect("a certificate");
        let pem = cert.build().to_pem().expect("a certificate");
        utf8_percent_encode(
            std::str::from_utf8(&pem).expect("PEM is ASCII"),
            NON_ALPHANUMERIC,
        )
        .to_string()
    }

    #[mononoke::fbinit_test]
    async fn without_token_login_requests_are_anonymous(fb: FacebookInit) {
        let middleware = middleware(fb, RequestAuth::default());
        assert!(
            allowed(&middleware, request("/repo/x", &[]))
                .await
                .is_empty()
        );
        assert!(
            allowed(
                &middleware,
                request("/repo/x", &[("authorization", ALICE_BEARER)])
            )
            .await
            .is_empty(),
            "tokens mean nothing without token login"
        );
    }

    #[mononoke::fbinit_test]
    async fn valid_token_sets_the_identities(fb: FacebookInit) {
        let middleware = middleware(fb, token_login());
        for authorization in [ALICE_BEARER, ALICE_BASIC] {
            assert_eq!(
                allowed(
                    &middleware,
                    request("/repo/x", &[("authorization", authorization)])
                )
                .await,
                identities(&["USER:alice", "GROUP:eng"]),
                "{authorization}"
            );
        }
    }

    #[mononoke::fbinit_test]
    async fn missing_credentials_get_a_basic_challenge(fb: FacebookInit) {
        let middleware = middleware(fb, token_login());
        let response = refused(&middleware, request("/repo/x", &[])).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(challenges(&response), vec![BASIC_CHALLENGE]);
    }

    #[mononoke::fbinit_test]
    async fn invalid_credentials_get_a_challenge(fb: FacebookInit) {
        let middleware = middleware(fb, token_login());
        let response = refused(
            &middleware,
            request("/repo/x", &[("authorization", "Bearer wrong")]),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            challenges(&response),
            vec![BASIC_CHALLENGE, BEARER_CHALLENGE]
        );

        // "git:wrong", a scheme the server does not speak, and not base64.
        for authorization in ["Basic Z2l0Ondyb25n", "Negotiate abc", "Basic !!!"] {
            let response = refused(
                &middleware,
                request("/repo/x", &[("authorization", authorization)]),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{authorization}"
            );
            assert_eq!(
                challenges(&response),
                vec![BASIC_CHALLENGE],
                "{authorization}"
            );
        }
    }

    #[mononoke::fbinit_test]
    async fn two_authorization_headers_are_refused(fb: FacebookInit) {
        let middleware = middleware(fb, token_login());
        let state = request(
            "/repo/x",
            &[
                ("authorization", ALICE_BEARER),
                ("authorization", ALICE_BASIC),
            ],
        );
        assert_eq!(
            refused(&middleware, state).await.status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[mononoke::fbinit_test]
    async fn unavailable_authenticator_is_a_503(fb: FacebookInit) {
        let middleware = middleware(fb, token_login());
        let response = refused(
            &middleware,
            request("/repo/x", &[("authorization", "Bearer unavailable")]),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(challenges(&response).is_empty());
    }

    #[mononoke::fbinit_test]
    async fn health_checks_need_no_credentials(fb: FacebookInit) {
        let middleware = middleware(fb, token_login());
        for path in ["/health_check", "/proxygen/health_check"] {
            assert!(
                allowed(&middleware, request(path, &[])).await.is_empty(),
                "{path}"
            );
        }
        for path in [
            "/repo/health_check",
            "/health_check/x",
            "/repo/download/health_check",
            "/",
        ] {
            assert_eq!(
                refused(&middleware, request(path, &[])).await.status(),
                StatusCode::UNAUTHORIZED,
                "{path}"
            );
        }
    }

    #[mononoke::fbinit_test]
    async fn verified_client_certificate_is_a_credential(fb: FacebookInit) {
        let middleware = middleware(fb, token_login());
        let cert = ["X509_SUBJECT_NAME:CN=client0"];

        let state = with_client_cert(request("/repo/x", &[]), &cert);
        assert_eq!(allowed(&middleware, state).await, identities(&cert));

        let state = with_client_cert(
            request("/repo/x", &[("authorization", ALICE_BEARER)]),
            &cert,
        );
        assert_eq!(
            allowed(&middleware, state).await,
            identities(&["USER:alice", "GROUP:eng"]),
            "a request logs in one way: the token's identities are all it has"
        );

        let state = with_client_cert(
            request("/repo/x", &[("authorization", "Bearer wrong")]),
            &cert,
        );
        assert_eq!(
            refused(&middleware, state).await.status(),
            StatusCode::UNAUTHORIZED,
            "a bad token is refused even with a certificate"
        );

        let state = with_client_cert(request("/repo/x", &[]), &[]);
        assert_eq!(
            refused(&middleware, state).await.status(),
            StatusCode::UNAUTHORIZED,
            "a connection without a certificate has no identities"
        );
    }

    /// Accepts any token, but reports that it cannot be relied on.
    struct Unhealthy;

    #[async_trait]
    impl TokenAuthenticator for Unhealthy {
        async fn authenticate(&self, _token: &str) -> Result<MononokeIdentitySet, AuthRejection> {
            Ok(identities(&["USER:alice"]))
        }

        async fn health(&self) -> Result<(), String> {
            Err("the token file has not loaded".to_string())
        }
    }

    #[mononoke::fbinit_test]
    async fn unhealthy_token_login_fails_health_checks_and_refuses_tokens(fb: FacebookInit) {
        let token_auth = TokenAuth::new(Arc::new(Unhealthy), "Mononoke").expect("valid realm");
        let middleware = middleware(
            fb,
            RequestAuth {
                token_auth: Some(token_auth),
                trust_client_cert_header: false,
            },
        );
        for state in [
            request("/health_check", &[]),
            request("/proxygen/health_check", &[]),
            request("/repo/x", &[("authorization", ALICE_BEARER)]),
        ] {
            let response = refused(&middleware, state).await;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
        // Still asked for credentials first.
        let response = refused(&middleware, request("/repo/x", &[])).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[mononoke::fbinit_test]
    async fn failed_logins_are_counted_by_the_peer_address(fb: FacebookInit) {
        let token_auth = TokenAuth::new(Arc::new(TestAuthenticator), "Mononoke")
            .expect("valid realm")
            .with_failed_login_limit(FailedLoginLimit {
                max_failures: 2,
                window: std::time::Duration::from_secs(60),
            });
        let middleware = middleware(
            fb,
            RequestAuth {
                token_auth: Some(token_auth),
                trust_client_cert_header: false,
            },
        );
        // An address in a header does not spread the failures.
        for claimed in ["192.0.2.1", "192.0.2.2"] {
            let state = request(
                "/repo/x",
                &[("authorization", "Bearer wrong"), (CLIENT_IP, claimed)],
            );
            assert_eq!(
                refused(&middleware, state).await.status(),
                StatusCode::UNAUTHORIZED
            );
        }
        let state = request(
            "/repo/x",
            &[("authorization", ALICE_BEARER), (CLIENT_IP, "192.0.2.3")],
        );
        let response = refused(&middleware, state).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(response.headers().contains_key(RETRY_AFTER));
        assert!(challenges(&response).is_empty());

        // Health checks and the first, anonymous, request of a client go on.
        assert!(
            allowed(&middleware, request("/health_check", &[]))
                .await
                .is_empty()
        );
        let response = refused(&middleware, request("/repo/x", &[])).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[mononoke::fbinit_test]
    async fn credentials_are_asked_for_before_client_info(fb: FacebookInit) {
        let middleware =
            MetadataMiddleware::new(fb, None, ClientEntryPoint::LfsServer, false, true)
                .with_request_auth(token_login());
        let response = refused(&middleware, request("/repo/objects/batch", &[])).await;
        assert_eq!(challenges(&response), vec![BASIC_CHALLENGE]);
    }

    #[mononoke::fbinit_test]
    async fn client_cert_header_needs_the_opt_in(fb: FacebookInit) {
        let header = client_cert_header("proxied");
        let from_header = identities(&["X509_SUBJECT_NAME:CN=proxied"]);
        let headers = [(INGRESS_LEAF_CERT_HEADER, header.as_str())];
        let middleware = |request_auth| {
            MetadataMiddleware::new(fb, None, ClientEntryPoint::SaplingRemoteApi, true, false)
                .with_request_auth(request_auth)
        };

        let opted_in = middleware(RequestAuth {
            token_auth: None,
            trust_client_cert_header: true,
        });
        assert_eq!(
            allowed(&opted_in, request("/repo/x", &headers)).await,
            from_header
        );

        // Only open-source builds need the opt-in.
        #[cfg(not(fbcode_build))]
        assert!(
            allowed(
                &middleware(RequestAuth::default()),
                request("/repo/x", &headers)
            )
            .await
            .is_empty(),
            "the header is ignored without the opt-in"
        );

        let with_tokens = middleware(RequestAuth {
            trust_client_cert_header: true,
            ..token_login()
        });
        assert_eq!(
            refused(&with_tokens, request("/repo/x", &headers))
                .await
                .status(),
            StatusCode::UNAUTHORIZED,
            "the header is not a credential under token login"
        );
        let mut headers = headers.to_vec();
        headers.push(("authorization", ALICE_BEARER));
        assert_eq!(
            allowed(&with_tokens, request("/repo/x", &headers)).await,
            identities(&["USER:alice", "GROUP:eng"]),
            "and adds no identities to a token's"
        );
    }

    #[mononoke::fbinit_test]
    async fn client_cert_header_is_ignored_with_verified_certificates(fb: FacebookInit) {
        let header = client_cert_header("proxied");
        let middleware = middleware(
            fb,
            RequestAuth {
                token_auth: None,
                trust_client_cert_header: true,
            },
        );
        let state = with_client_cert(
            request("/repo/x", &[(INGRESS_LEAF_CERT_HEADER, header.as_str())]),
            &["X509_SUBJECT_NAME:CN=client0"],
        );
        assert_eq!(
            allowed(&middleware, state).await,
            identities(&["X509_SUBJECT_NAME:CN=client0"])
        );
    }
}
