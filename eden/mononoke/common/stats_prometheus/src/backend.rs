/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! The `stats` crate's traits, implemented over a [`Registry`].

use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use fbinit::FacebookInit;
use stats_traits::stat_types::BoxHistogram;
use stats_traits::stat_types::BoxLocalCounter;
use stats_traits::stat_types::BoxLocalHistogram;
use stats_traits::stat_types::BoxLocalTimeseries;
use stats_traits::stat_types::BoxSingletonCounter;
use stats_traits::stat_types::Counter;
use stats_traits::stat_types::Histogram;
use stats_traits::stat_types::SingletonCounter;
use stats_traits::stat_types::Timeseries;
use stats_traits::stats_manager::AggregationType;
use stats_traits::stats_manager::BoxStatsManager;
use stats_traits::stats_manager::BucketConfig;
use stats_traits::stats_manager::StatsManager;
use stats_traits::stats_manager::StatsManagerFactory;

use crate::registry::CounterCell;
use crate::registry::DerivedReader;
use crate::registry::GaugeCell;
use crate::registry::HistogramCell;
use crate::registry::Registry;
use crate::registry::TimeseriesCell;
use crate::registry::default_bounds;
use crate::registry::linear_bounds;

/// Creates stats that record into a [`Registry`].
pub struct PrometheusStatsFactory {
    registry: Registry,
}

impl PrometheusStatsFactory {
    pub fn new(registry: Registry) -> Self {
        Self { registry }
    }
}

impl StatsManagerFactory for PrometheusStatsFactory {
    fn create(&self) -> BoxStatsManager {
        Box::new(PrometheusStatsManager {
            registry: self.registry.clone(),
        })
    }

    fn create_singleton_counter(&self, name: &str) -> Option<BoxSingletonCounter> {
        Some(Box::new(SingletonCounterHandle::new(
            self.registry.clone(),
            name,
        )))
    }
}

/// Stats record straight into shared atomics, so there is nothing to
/// aggregate; the periodic call only drives windowed reads.
struct PrometheusStatsManager {
    registry: Registry,
}

impl StatsManager for PrometheusStatsManager {
    fn aggregate(&self) {
        self.registry.tick();
    }

    fn create_counter(&self, name: &str) -> BoxLocalCounter {
        Box::new(CounterHandle(self.registry.counter(name)))
    }

    fn create_timeseries(
        &self,
        name: &str,
        aggregation_types: &[AggregationType],
        _intervals: &[Duration],
    ) -> BoxLocalTimeseries {
        Box::new(TimeseriesHandle(
            self.registry.timeseries(name, aggregation_types),
        ))
    }

    fn create_histogram(
        &self,
        name: &str,
        _aggregation_types: &[AggregationType],
        conf: BucketConfig,
        _percentiles: &[u8],
    ) -> BoxLocalHistogram {
        Box::new(HistogramHandle(
            self.registry.histogram(name, linear_bounds(&conf)),
        ))
    }

    fn create_quantile_stat(
        &self,
        name: &str,
        _aggregation_types: &[AggregationType],
        _percentiles: &[f32],
        _intervals: &[Duration],
    ) -> BoxHistogram {
        Box::new(HistogramHandle(
            self.registry.histogram(name, default_bounds()),
        ))
    }
}

struct CounterHandle(Arc<CounterCell>);

impl Counter for CounterHandle {
    fn increment_value(&self, value: i64) {
        self.0.add(value);
    }
}

struct TimeseriesHandle(Arc<TimeseriesCell>);

impl Timeseries for TimeseriesHandle {
    fn add_value(&self, value: i64) {
        self.0.add(value, 1);
    }

    fn add_value_aggregated(&self, value: i64, nsamples: u32) {
        self.0.add(value, nsamples.into());
    }
}

struct HistogramHandle(Arc<HistogramCell>);

impl Histogram for HistogramHandle {
    fn add_value(&self, value: i64) {
        self.0.observe(value, 1);
    }

    fn add_repeated_value(&self, value: i64, nsamples: u32) {
        self.0.observe(value, nsamples.into());
    }
}

/// A gauge that reads back what was set. A name that was never set reads
/// `<timeseries>.<sum|count|avg|rate|pct>[.<seconds>]` computed from the
/// timeseries, which is how load shedding refers to stats, or else the
/// counter of that name.
pub(crate) struct SingletonCounterHandle {
    registry: Registry,
    name: String,
    /// Created on the first write, so that a name that is only read exports
    /// nothing. `None` once the registry has refused the gauge: writes are
    /// then dropped and it reads as unset.
    cell: OnceLock<Option<Arc<GaugeCell>>>,
    derived: OnceLock<DerivedReader>,
}

impl SingletonCounterHandle {
    pub(crate) fn new(registry: Registry, name: &str) -> Self {
        Self {
            registry,
            name: name.to_string(),
            cell: OnceLock::new(),
            derived: OnceLock::new(),
        }
    }

    fn cell(&self) -> Option<&GaugeCell> {
        self.cell
            .get_or_init(|| self.registry.gauge(&self.name))
            .as_deref()
    }

    pub(crate) fn set(&self, value: i64) {
        if let Some(cell) = self.cell() {
            cell.set(value);
        }
    }

    pub(crate) fn increment(&self, value: i64) {
        if let Some(cell) = self.cell() {
            cell.add(value);
        }
    }

    pub(crate) fn get(&self) -> Option<i64> {
        match self.cell.get() {
            Some(Some(cell)) => {
                if let Some(value) = cell.get() {
                    return Some(value);
                }
            }
            Some(None) => {}
            // Another handle may have written the gauge since: look again
            // on every read until it has.
            None => {
                if let Some(cell) = self.registry.find_gauge(&self.name)
                    && let Some(value) = self.cell.get_or_init(|| Some(cell)).as_ref()?.get()
                {
                    return Some(value);
                }
            }
        }
        if let Some(derived) = self.derived.get() {
            return Some(derived.read());
        }
        // The timeseries may be created after this handle: as above.
        if let Some(derived) = self.registry.derived_reader(&self.name) {
            return Some(self.derived.get_or_init(|| derived).read());
        }
        self.registry.read_counter(&self.name)
    }
}

impl SingletonCounter for SingletonCounterHandle {
    fn set_value(&self, _fb: FacebookInit, value: i64) {
        self.set(value);
    }

    fn increment_value(&self, _fb: FacebookInit, value: i64) {
        self.increment(value);
    }

    fn get_value(&self, _fb: FacebookInit) -> Option<i64> {
        self.get()
    }
}
