/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use gotham_ext::middleware::post_request::PostResponseInfo;
use http::StatusCode;
use stats::prelude::*;

define_stats! {
    prefix = "mononoke.git.request";
    duration_ms: dynamic_quantile_stat("{}.duration_ms", (method: String); Average, Sum, Count; P 50, P 95, P 99; Duration::from_secs(60)),
}

/// Record the request's duration by method. Request counts by method and
/// status class are recorded by the caller.
pub fn log_ods3(
    info: &PostResponseInfo,
    _status: &StatusCode,
    method: String,
    _method_variants: String,
    _repo: String,
    _request_load: Option<f64>,
) {
    if let Some(duration) = info.duration {
        let millis = duration.as_millis().try_into().unwrap_or(i64::MAX);
        STATS::duration_ms.add_value(millis, (method,));
    }
}
