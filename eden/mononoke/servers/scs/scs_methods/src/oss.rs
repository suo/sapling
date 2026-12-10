/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use metadata::Metadata;
use mononoke_api::CoreContext;
use mononoke_app::MononokeApp;
use mononoke_configs::MononokeConfigs;
use mononoke_thrift_server::RequestContext;
use permission_checker::MononokeIdentity;
use repo_authorization::AuthorizationContext;
use scuba_ext::MononokeScubaSampleBuilder;
use stats::prelude::*;

use crate::request_observability::RequestEvent;
use crate::request_observability::RequestOutcome;
use crate::request_observability::RequestType;
use crate::specifiers::SpecifierExt;

define_stats! {
    prefix = "mononoke.scs_server.method";
    requests: dynamic_timeseries("{}.requests", (method: String); Rate, Sum),
    request_errors: dynamic_timeseries("{}.request_errors", (method: String); Rate, Sum),
    internal_errors: dynamic_timeseries("{}.internal_errors", (method: String); Rate, Sum),
    overload_errors: dynamic_timeseries("{}.overload_errors", (method: String); Rate, Sum),
    cancelled: dynamic_timeseries("{}.cancelled", (method: String); Rate, Sum),
    duration_ms: dynamic_quantile_stat("{}.duration_ms", (method: String); Average, Sum, Count; P 50, P 95, P 99; Duration::from_secs(60)),
}

/// Count finished requests by method and outcome, and record their duration.
/// The fbcode implementation feeds a schematized logger instead.
pub(crate) fn observe_request(
    method: &str,
    _repo: Option<String>,
    _request_type: RequestType,
    event: RequestEvent,
    outcome: Option<RequestOutcome>,
    duration: Option<std::time::Duration>,
) {
    let method = || (method.to_string(),);
    match event {
        // A request ends once: a started stream reports its end separately.
        RequestEvent::StreamStarted | RequestEvent::StreamChunk => return,
        RequestEvent::Cancelled => STATS::cancelled.add_value(1, method()),
        RequestEvent::Complete | RequestEvent::StreamComplete => {}
    }
    STATS::requests.add_value(1, method());
    match outcome {
        Some(RequestOutcome::RequestError) => STATS::request_errors.add_value(1, method()),
        Some(RequestOutcome::InternalError | RequestOutcome::PollError) => {
            STATS::internal_errors.add_value(1, method())
        }
        Some(RequestOutcome::OverloadError) => STATS::overload_errors.add_value(1, method()),
        Some(RequestOutcome::Success) | None => {}
    }
    if let Some(duration) = duration {
        let millis = duration.as_millis().try_into().unwrap_or(i64::MAX);
        STATS::duration_ms.add_value(millis, method());
    }
}

#[derive(Clone, Default)]
pub(crate) struct RequestState;

impl RequestState {
    pub(crate) async fn new(_app: &MononokeApp) -> anyhow::Result<Self> {
        Ok(Self)
    }

    pub(crate) fn always_log(
        &self,
        _req_ctxt: &RequestContext,
    ) -> Result<bool, scs_errors::ServiceError> {
        Ok(false)
    }

    pub(crate) fn add_scuba_params(
        &self,
        _req_ctxt: &RequestContext,
        _specifier: Option<&dyn SpecifierExt>,
        _configs: &MononokeConfigs,
        _scuba: &mut MononokeScubaSampleBuilder,
    ) -> Result<(), scs_errors::ServiceError> {
        Ok(())
    }

    pub(crate) async fn create_metadata(
        &self,
        _req_ctxt: &RequestContext,
    ) -> Result<Metadata, scs_errors::ServiceError> {
        let client_info = clientinfo::ClientInfo::default_with_entry_point(
            clientinfo::ClientEntryPoint::ScsServer,
        );
        let identities = [MononokeIdentity::oss_local()].into_iter().collect();
        let mut metadata = Metadata::new(None, identities, false, false, None, None).await;
        metadata.add_client_info(client_info);
        Ok(metadata)
    }
}

/// The OSS transport cannot authenticate callers, so requests are not
/// subject to access control.
pub(crate) fn request_authorization_context(_ctx: &CoreContext) -> AuthorizationContext {
    AuthorizationContext::new_oss_local()
}

/// Service writes need an authenticated service caller, which the OSS
/// transport cannot provide, so requests naming a service are refused.
pub(crate) fn service_authorization_context(
    ctx: &CoreContext,
    service_name: Option<String>,
) -> Result<AuthorizationContext, scs_errors::ServiceError> {
    if service_name.is_some() {
        return Err(scs_errors::invalid_request(
            "service_identity is not accepted by OSS builds".to_string(),
        )
        .into());
    }
    Ok(request_authorization_context(ctx))
}

pub(crate) fn set_nocache_header(_req_ctxt: &RequestContext) {}

#[derive(Clone, Default)]
pub(crate) struct ThriftCachePolicy;

impl ThriftCachePolicy {
    pub(crate) fn new(_app: &MononokeApp) -> Self {
        Self
    }

    pub(crate) fn apply(
        &self,
        _ctx: &CoreContext,
        _repo: &mononoke_api::RepoContext<mononoke_api::Repo>,
    ) -> Result<(), scs_errors::ServiceError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use fbinit::FacebookInit;
    use mononoke_macros::mononoke;

    use super::*;

    #[mononoke::fbinit_test]
    fn requests_are_not_subject_to_access_control(fb: FacebookInit) {
        let ctx = CoreContext::test_mock(fb);
        assert_eq!(
            request_authorization_context(&ctx),
            AuthorizationContext::new_oss_local()
        );
        assert_eq!(
            service_authorization_context(&ctx, None)
                .expect("a request without a service identity should be accepted"),
            AuthorizationContext::new_oss_local()
        );
    }

    #[mononoke::fbinit_test]
    fn requests_naming_a_service_are_refused(fb: FacebookInit) {
        let ctx = CoreContext::test_mock(fb);
        assert!(service_authorization_context(&ctx, Some("some_service".to_string())).is_err());
    }

    #[mononoke::test]
    async fn requests_carry_the_oss_local_identity() {
        let Ok(metadata) = RequestState.create_metadata(&RequestContext::new()).await else {
            panic!("OSS request metadata should be created");
        };
        assert_eq!(
            metadata.identities().iter().cloned().collect::<Vec<_>>(),
            vec![MononokeIdentity::oss_local()]
        );
    }
}
