/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! A backend for the `stats` crate that keeps every stat in process memory
//! and writes them in the Prometheus text exposition format.
//!
//! Stat types map to metric types as follows:
//!
//! * `counter`: a counter, `<name>_total`.
//! * `timeseries`: a counter `<name>_total` holding the sum of the values
//!   added (aggregations `Sum`, `Rate`) or the number of values added
//!   (`Count`); with `Average` or `Percent`, or with both a sum and a count,
//!   a summary without quantiles: `<name>_sum` and `<name>_count`.
//! * `histogram` and `quantile_stat`: a histogram, `<name>_bucket`,
//!   `<name>_sum` and `<name>_count`.
//! * `singleton_counter`: a gauge, exported once it has been set.
//!
//! Names are mapped by [`naming::metric_name`]; the stat families listed in
//! [`naming::LABEL_RULES`] turn their dynamic name components into labels.

mod backend;
pub mod naming;
mod process;
mod registry;
mod render;

use std::sync::LazyLock;
use std::sync::Once;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

pub use crate::backend::PrometheusStatsFactory;
pub use crate::registry::DEFAULT_MAX_SERIES;
pub use crate::registry::Registry;
pub use crate::render::CONTENT_TYPE;

static GLOBAL: LazyLock<Registry> = LazyLock::new(Registry::new);
static REGISTER: Once = Once::new();

/// The registry that stats record into once [`register`] has been called.
pub fn global_registry() -> &'static Registry {
    &GLOBAL
}

/// Make the `stats` crate record into the global registry.
///
/// The `stats` crate settles on its default backend when the first stat is
/// used and refuses another after that. On Linux and macOS a program that
/// links this crate is therefore registered when it is loaded, before
/// `main`, and this call does nothing. Elsewhere, call this before the first
/// stat of the process is used. Calls after the first do nothing.
pub fn register() {
    REGISTER.call_once(|| {
        stats::register_stats_manager_factory(PrometheusStatsFactory::new(GLOBAL.clone()));
    });
}

static REGISTERED_AT_LOAD: AtomicBool = AtomicBool::new(false);

/// Whether stats were registered before `main` began.
pub fn registered_at_load() -> bool {
    REGISTERED_AT_LOAD.load(Ordering::Relaxed)
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
mod at_load {
    use std::sync::atomic::Ordering;

    extern "C" fn register() {
        super::register();
        super::REGISTERED_AT_LOAD.store(true, Ordering::Relaxed);
    }

    /// An entry in the list of functions the loader runs before `main`.
    #[used]
    #[cfg_attr(
        any(target_os = "linux", target_os = "android"),
        unsafe(link_section = ".init_array")
    )]
    #[cfg_attr(
        target_vendor = "apple",
        unsafe(link_section = "__DATA,__mod_init_func")
    )]
    static REGISTER: extern "C" fn() = register;
}

/// The global registry, build information and process metrics in the
/// Prometheus text exposition format.
pub fn render_metrics() -> String {
    let mut out = String::new();
    GLOBAL.render(&mut out);
    process::render(&mut out);
    out
}

#[cfg(test)]
mod tests;
