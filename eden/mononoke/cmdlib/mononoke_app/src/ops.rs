/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! The metrics and health listener of open-source builds.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::Result;
use clap::Args;
use ops_listener::Endpoints;
use ops_listener::Readiness;
use tracing::info;

use crate::monitoring::ReadyFlagService;

/// Command line arguments for the metrics and health listener
#[derive(Args, Debug)]
#[clap(next_help_heading = "METRICS OPTIONS")]
pub struct OpsListenerArgs {
    /// Serve Prometheus metrics (/metrics), liveness (/healthz) and readiness
    /// (/readyz) over plain HTTP on HOST:PORT. A bare PORT listens on
    /// 127.0.0.1 only
    #[clap(long, value_name = "HOST:PORT")]
    pub metrics_host_port: Option<String>,

    /// Write the address the metrics listener bound to this file
    #[clap(long, value_name = "PATH", requires = "metrics_host_port")]
    pub metrics_bound_address_file: Option<PathBuf>,

    /// Most metric series (lines of /metrics) to export. Stats created past
    /// this are not exported; per-repository series stop at half of it, and
    /// a quarter is kept for request and storage stats
    #[clap(long, value_name = "COUNT", default_value_t = stats_prometheus::DEFAULT_MAX_SERIES)]
    pub metrics_max_series: usize,
}

impl OpsListenerArgs {
    /// Start the listener if one was asked for. `/readyz` answers 200 from
    /// the moment `ready` is set until `quiescing` is.
    pub(crate) fn start(&self, ready: ReadyFlagService, quiescing: Arc<AtomicBool>) -> Result<()> {
        stats_prometheus::global_registry().set_max_series(self.metrics_max_series);
        let Some(host_port) = &self.metrics_host_port else {
            return Ok(());
        };
        let endpoints = Endpoints {
            metrics: Box::new(stats_prometheus::render_metrics),
            metrics_content_type: stats_prometheus::CONTENT_TYPE,
            readiness: Box::new(move || readiness(&ready, &quiescing)),
        };
        let addr = ops_listener::spawn(host_port, endpoints)?;
        info!("Serving /metrics, /healthz and /readyz on http://{}", addr);
        if let Some(path) = &self.metrics_bound_address_file {
            fs::write(path, format!("{addr}\n"))
                .with_context(|| format!("Failed to write {}", path.display()))?;
        }
        Ok(())
    }
}

fn readiness(ready: &ReadyFlagService, quiescing: &AtomicBool) -> Readiness {
    if quiescing.load(Ordering::Relaxed) {
        Readiness::Stopping
    } else if ready.is_ready() {
        Readiness::Ready
    } else {
        Readiness::Starting
    }
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;

    /// A stat used before the backend is registered would abort the
    /// process, so programs that link this crate register it before `main`.
    #[cfg(target_os = "linux")]
    #[mononoke::test]
    fn stats_are_registered_before_main() {
        assert!(stats_prometheus::registered_at_load());
        // Building an app after that is safe whatever used a stat first.
        stats_prometheus::register();
    }

    #[mononoke::test]
    fn ready_only_between_startup_and_shutdown() {
        let ready = ReadyFlagService::new();
        let quiescing = AtomicBool::new(false);
        assert_eq!(readiness(&ready, &quiescing), Readiness::Starting);
        ready.set_ready();
        assert_eq!(readiness(&ready, &quiescing), Readiness::Ready);
        quiescing.store(true, Ordering::Relaxed);
        assert_eq!(readiness(&ready, &quiescing), Readiness::Stopping);

        // Shutting down before ever becoming ready is still stopping.
        let quiescing = AtomicBool::new(true);
        assert_eq!(
            readiness(&ReadyFlagService::new(), &quiescing),
            Readiness::Stopping
        );
    }
}
