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
    prefix = "mononoke.edenapi.request";
    failure_mid_response: dynamic_timeseries("{}.failure_mid_response", (method: String); Rate, Sum),
}

/// Count responses that failed after a success status had been sent, which
/// the per-status counters record as successes.
pub fn log_ods3(
    info: &PostResponseInfo,
    status: &StatusCode,
    method: String,
    _request_load: Option<f64>,
    _batch_size: Option<f64>,
) {
    if status.is_success() && info.error_count() > 0 {
        STATS::failure_mid_response.add_value(1, (method,));
    }
}
