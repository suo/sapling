/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! In-process storage for stats, shared by every thread.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use stats_traits::stats_manager::AggregationType;
use stats_traits::stats_manager::BucketConfig;

use crate::naming;
use crate::naming::Labels;

/// Default for the number of series a registry exports.
pub const DEFAULT_MAX_SERIES: usize = 20_000;

/// Windowed reads kept per registry; a read of one more has no value.
const MAX_WINDOWS: usize = 4096;

const TICK_INTERVAL: Duration = Duration::from_secs(1);

/// Labels whose values come from data (the repositories served, their
/// bookmarks) rather than from code or configuration. Series that carry one
/// may use only part of the limit: see [`Registry::set_max_series`].
const DATA_LABELS: &[&str] = &["repo", "bookmark"];

/// Prefixes of the stats that say whether requests and storage work: the
/// request stats of the servers, the blobstore and SQL. Their names come
/// from code and configuration, and part of the limit is kept for them.
const RESERVED_PREFIXES: &[&str] = &[
    "mononoke.edenapi.request.",
    "mononoke.git.request.",
    "mononoke.lfs.request.",
    "mononoke.scs_server.",
    "mononoke.blobstore.",
    "mononoke.sql_telemetry.",
];

/// Which part of the limit a stat counts against.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pool {
    /// One of [`RESERVED_PREFIXES`]: bounded by the limit only.
    Reserved,
    /// Carries one of [`DATA_LABELS`].
    Data,
    /// Everything else.
    Other,
}

/// Negative values given to stats that are exported as counters.
struct NegativeSamples {
    count: AtomicU64,
    /// Whether the first one is worth a log line.
    report: bool,
}

impl NegativeSamples {
    fn new(report: bool) -> Arc<Self> {
        Arc::new(Self {
            count: AtomicU64::new(0),
            report,
        })
    }

    fn note(&self) {
        if self.count.fetch_add(1, Ordering::Relaxed) == 0 && self.report {
            tracing::warn!(
                "A stat exported as a counter was given a negative value; \
                 such values are left out of the exported counter"
            );
        }
    }
}

pub(crate) struct CounterCell {
    value: AtomicI64,
    /// The sum of the non-negative increments: what a counter may export.
    increase: AtomicU64,
    negative: Arc<NegativeSamples>,
}

impl CounterCell {
    fn new(negative: Arc<NegativeSamples>) -> Self {
        Self {
            value: AtomicI64::new(0),
            increase: AtomicU64::new(0),
            negative,
        }
    }

    pub(crate) fn add(&self, value: i64) {
        self.value.fetch_add(value, Ordering::Relaxed);
        match u64::try_from(value) {
            Ok(value) => {
                self.increase.fetch_add(value, Ordering::Relaxed);
            }
            Err(_) => self.negative.note(),
        }
    }

    pub(crate) fn get(&self) -> i64 {
        self.value.load(Ordering::Relaxed)
    }

    pub(crate) fn increase(&self) -> u64 {
        self.increase.load(Ordering::Relaxed)
    }
}

pub(crate) struct TimeseriesCell {
    sum: AtomicI64,
    /// The sum of the non-negative values: what a counter may export.
    increase: AtomicU64,
    count: AtomicU64,
    created: Instant,
    negative: Arc<NegativeSamples>,
}

impl TimeseriesCell {
    fn new(negative: Arc<NegativeSamples>) -> Self {
        Self {
            sum: AtomicI64::new(0),
            increase: AtomicU64::new(0),
            count: AtomicU64::new(0),
            created: Instant::now(),
            negative,
        }
    }

    pub(crate) fn add(&self, value: i64, samples: u64) {
        self.sum.fetch_add(value, Ordering::Relaxed);
        self.count.fetch_add(samples, Ordering::Relaxed);
        match u64::try_from(value) {
            Ok(value) => {
                self.increase.fetch_add(value, Ordering::Relaxed);
            }
            Err(_) => self.negative.note(),
        }
    }

    pub(crate) fn sum(&self) -> i64 {
        self.sum.load(Ordering::Relaxed)
    }

    pub(crate) fn increase(&self) -> u64 {
        self.increase.load(Ordering::Relaxed)
    }

    pub(crate) fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }
}

pub(crate) struct GaugeCell {
    value: AtomicI64,
    set: AtomicBool,
}

impl GaugeCell {
    pub(crate) fn set(&self, value: i64) {
        self.value.store(value, Ordering::Relaxed);
        self.set.store(true, Ordering::Relaxed);
    }

    pub(crate) fn add(&self, value: i64) {
        self.value.fetch_add(value, Ordering::Relaxed);
        self.set.store(true, Ordering::Relaxed);
    }

    /// The value, once it has been set or incremented.
    pub(crate) fn get(&self) -> Option<i64> {
        self.set
            .load(Ordering::Relaxed)
            .then(|| self.value.load(Ordering::Relaxed))
    }
}

pub(crate) struct HistogramCell {
    /// Inclusive upper bounds, ascending. One more bucket follows for +Inf.
    bounds: Vec<i64>,
    buckets: Vec<AtomicU64>,
    sum: AtomicI64,
}

impl HistogramCell {
    fn new(bounds: Vec<i64>) -> Self {
        let buckets = (0..=bounds.len()).map(|_| AtomicU64::new(0)).collect();
        Self {
            bounds,
            buckets,
            sum: AtomicI64::new(0),
        }
    }

    pub(crate) fn observe(&self, value: i64, samples: u64) {
        let bucket = self.bounds.partition_point(|bound| *bound < value);
        self.buckets[bucket].fetch_add(samples, Ordering::Relaxed);
        self.sum
            .fetch_add(value.wrapping_mul(samples as i64), Ordering::Relaxed);
    }

    pub(crate) fn bounds(&self) -> &[i64] {
        &self.bounds
    }

    /// Per-bucket (not cumulative) counts; the last is the +Inf bucket.
    pub(crate) fn bucket_counts(&self) -> Vec<u64> {
        self.buckets
            .iter()
            .map(|bucket| bucket.load(Ordering::Relaxed))
            .collect()
    }

    pub(crate) fn sum(&self) -> i64 {
        self.sum.load(Ordering::Relaxed)
    }
}

/// What a timeseries exports, from the aggregations its definition asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeseriesExport {
    /// Sum of the values added: a counter.
    Sum,
    /// Number of values added: a counter.
    Count,
    /// Both, as a summary without quantiles, so an average can be derived.
    SumAndCount,
}

impl TimeseriesExport {
    pub fn from_aggregations(aggregations: &[AggregationType]) -> Self {
        let mut sum = false;
        let mut count = false;
        for aggregation in aggregations {
            match aggregation {
                AggregationType::Sum | AggregationType::Rate => sum = true,
                AggregationType::Count => count = true,
                AggregationType::Average | AggregationType::Percent => {
                    sum = true;
                    count = true;
                }
            }
        }
        match (sum, count) {
            (true, false) => Self::Sum,
            (false, true) => Self::Count,
            _ => Self::SumAndCount,
        }
    }
}

#[derive(Clone)]
pub(crate) enum Cell {
    Counter(Arc<CounterCell>),
    Timeseries(Arc<TimeseriesCell>, TimeseriesExport),
    Gauge(Arc<GaugeCell>),
    Histogram(Arc<HistogramCell>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FamilyKind {
    Counter,
    Gauge,
    Summary,
    Histogram,
}

impl FamilyKind {
    pub(crate) fn type_name(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::Gauge => "gauge",
            Self::Summary => "summary",
            Self::Histogram => "histogram",
        }
    }

    fn family_name(self, metric: &str) -> String {
        match self {
            Self::Counter if !metric.ends_with("_total") => format!("{metric}_total"),
            _ => metric.to_string(),
        }
    }

    /// Every sample name a family of this kind writes.
    fn sample_names(self, family: &str) -> Vec<String> {
        let suffixes: &[&str] = match self {
            Self::Counter | Self::Gauge => &[],
            Self::Summary => &["_sum", "_count"],
            Self::Histogram => &["_bucket", "_sum", "_count"],
        };
        std::iter::once(family.to_string())
            .chain(suffixes.iter().map(|suffix| format!("{family}{suffix}")))
            .collect()
    }
}

impl Cell {
    pub(crate) fn kind(&self) -> FamilyKind {
        match self {
            Self::Counter(_) => FamilyKind::Counter,
            Self::Timeseries(_, TimeseriesExport::SumAndCount) => FamilyKind::Summary,
            Self::Timeseries(..) => FamilyKind::Counter,
            Self::Gauge(_) => FamilyKind::Gauge,
            Self::Histogram(_) => FamilyKind::Histogram,
        }
    }

    /// Lines this cell writes: each is a series to whoever scrapes them.
    fn samples(&self) -> usize {
        match self {
            Self::Histogram(cell) => cell.bounds.len() + 3,
            Self::Timeseries(_, TimeseriesExport::SumAndCount) => 2,
            Self::Counter(_) | Self::Gauge(_) | Self::Timeseries(..) => 1,
        }
    }

    /// Index of this stat type in `Inner::stats`.
    fn stat_type(&self) -> usize {
        match self {
            Self::Counter(_) => COUNTER,
            Self::Timeseries(..) => TIMESERIES,
            Self::Gauge(_) => GAUGE,
            Self::Histogram(_) => HISTOGRAM,
        }
    }
}

const COUNTER: usize = 0;
const TIMESERIES: usize = 1;
const GAUGE: usize = 2;
const HISTOGRAM: usize = 3;

struct Family {
    kind: FamilyKind,
    help: Arc<str>,
    series: BTreeMap<Arc<Labels>, Cell>,
}

/// A family as it was when a scrape began, to be written without a lock.
pub(crate) struct FamilySnapshot {
    pub(crate) name: Arc<str>,
    pub(crate) kind: FamilyKind,
    pub(crate) help: Arc<str>,
    pub(crate) series: Vec<(Arc<Labels>, Cell)>,
}

#[derive(Default)]
struct Inner {
    /// Exported stats by stat type and name. Nothing else is kept by name.
    stats: [HashMap<String, Cell>; 4],
    families: BTreeMap<Arc<str>, Family>,
    /// Sample names in use, so that no two families write the same one.
    claimed: HashSet<String>,
    /// Series exported; those in [`Pool::Data`]; those outside
    /// [`Pool::Reserved`].
    series: usize,
    data_series: usize,
    unreserved_series: usize,
}

#[derive(Clone, Copy)]
struct Snapshot {
    at: Instant,
    sum: i64,
    count: u64,
}

/// Recent history of one timeseries, for reads over a trailing interval.
struct Window {
    cell: Arc<TimeseriesCell>,
    interval: Duration,
    snapshots: Mutex<VecDeque<Snapshot>>,
}

impl Window {
    fn new(cell: Arc<TimeseriesCell>, interval: Duration, now: Instant) -> Self {
        let window = Self {
            cell,
            interval,
            snapshots: Mutex::new(VecDeque::new()),
        };
        window.record(now);
        window
    }

    fn record(&self, now: Instant) {
        let mut snapshots = self.snapshots.lock().expect("poisoned lock");
        let granularity = (self.interval / 60).max(Duration::from_millis(500));
        if snapshots
            .back()
            .is_none_or(|last| now.duration_since(last.at) >= granularity)
        {
            snapshots.push_back(Snapshot {
                at: now,
                sum: self.cell.sum(),
                count: self.cell.count(),
            });
        }
        // Keep one snapshot at or before the start of the interval.
        while snapshots.len() >= 2 && now.duration_since(snapshots[1].at) >= self.interval {
            snapshots.pop_front();
        }
    }

    /// Sum and count added over the interval, and the time actually covered.
    ///
    /// The totals at the start of the interval are interpolated between the
    /// snapshots on either side of it. With regular ticks that is close to
    /// exact; when nothing recorded a snapshot for longer than the interval,
    /// it attributes to the interval its share of what was added since the
    /// last one, rather than all of it.
    fn delta(&self, now: Instant) -> (i64, u64, Duration) {
        self.record(now);
        let current = Snapshot {
            at: now,
            sum: self.cell.sum(),
            count: self.cell.count(),
        };
        let snapshots = self.snapshots.lock().expect("poisoned lock");
        let before = *snapshots.front().expect("a window always has a snapshot");
        let covered = now.duration_since(before.at);
        if covered <= self.interval {
            // The window is younger than its interval: everything counts.
            return (
                current.sum.wrapping_sub(before.sum),
                current.count.wrapping_sub(before.count),
                covered,
            );
        }
        // `record` left at most one snapshot from before the interval.
        let after = snapshots.get(1).copied().unwrap_or(current);
        let gap = after.at.duration_since(before.at).as_secs_f64();
        let into_gap = (covered - self.interval).as_secs_f64();
        let share = if gap > 0.0 {
            (into_gap / gap).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let start_sum = before.sum as f64 + after.sum.wrapping_sub(before.sum) as f64 * share;
        let start_count =
            before.count as f64 + after.count.wrapping_sub(before.count) as f64 * share;
        (
            (current.sum as f64 - start_sum).round() as i64,
            (current.count as f64 - start_count).round().max(0.0) as u64,
            self.interval,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Aggregation {
    Sum,
    Count,
    Average,
    Rate,
    Percent,
}

/// Split `<stat>.<aggregation>[.<seconds>]`, the key a timeseries is read
/// back under.
fn parse_derived(name: &str) -> Option<(&str, Aggregation, Option<u64>)> {
    let (head, last) = name.rsplit_once('.')?;
    let (stat, aggregation, interval) =
        if !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()) {
            let (stat, aggregation) = head.rsplit_once('.')?;
            (stat, aggregation, Some(last.parse().ok()?))
        } else {
            (head, last, None)
        };
    let aggregation = match aggregation {
        "sum" => Aggregation::Sum,
        "count" => Aggregation::Count,
        "avg" => Aggregation::Average,
        "rate" => Aggregation::Rate,
        "pct" => Aggregation::Percent,
        _ => return None,
    };
    Some((stat, aggregation, interval))
}

fn aggregate(aggregation: Aggregation, sum: i64, count: u64, elapsed: Duration) -> i64 {
    match aggregation {
        Aggregation::Sum => sum,
        Aggregation::Count => i64::try_from(count).unwrap_or(i64::MAX),
        Aggregation::Average => match count {
            0 => 0,
            count => (sum as f64 / count as f64) as i64,
        },
        Aggregation::Rate => (sum as f64 / elapsed.as_secs_f64().max(1.0)) as i64,
        Aggregation::Percent => match count {
            0 => 0,
            count => (100.0 * sum as f64 / count as f64) as i64,
        },
    }
}

/// Reads one aggregation of a timeseries, over a trailing interval or since
/// the timeseries was created.
pub(crate) struct DerivedReader {
    cell: Arc<TimeseriesCell>,
    aggregation: Aggregation,
    window: Option<Arc<Window>>,
}

impl DerivedReader {
    pub(crate) fn read(&self) -> i64 {
        let now = Instant::now();
        let (sum, count, elapsed) = match &self.window {
            Some(window) => window.delta(now),
            None => (
                self.cell.sum(),
                self.cell.count(),
                now.duration_since(self.cell.created),
            ),
        };
        aggregate(self.aggregation, sum, count, elapsed)
    }
}

struct Shared {
    inner: RwLock<Inner>,
    /// `Inner::series`, readable without the lock.
    series: AtomicUsize,
    max_series: AtomicUsize,
    refused: AtomicU64,
    negative: Arc<NegativeSamples>,
    /// Where stats that were refused record: one cell for all of them.
    counter_sink: Arc<CounterCell>,
    timeseries_sink: Arc<TimeseriesCell>,
    histogram_sink: Arc<HistogramCell>,
    windows: Mutex<HashMap<(String, u64), Arc<Window>>>,
    start: Instant,
    last_tick_ms: AtomicU64,
}

/// A set of stats and the metric families they export. Cheap to clone.
#[derive(Clone)]
pub struct Registry {
    shared: Arc<Shared>,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl Registry {
    pub fn new() -> Self {
        let mut inner = Inner::default();
        for name in crate::render::RESERVED_SAMPLE_NAMES {
            inner.claimed.insert(name.to_string());
        }
        let negative = NegativeSamples::new(true);
        // Not counted: what goes to a sink is thrown away.
        let unused = NegativeSamples::new(false);
        Self {
            shared: Arc::new(Shared {
                inner: RwLock::new(inner),
                series: AtomicUsize::new(0),
                max_series: AtomicUsize::new(DEFAULT_MAX_SERIES),
                refused: AtomicU64::new(0),
                negative,
                counter_sink: Arc::new(CounterCell::new(unused.clone())),
                timeseries_sink: Arc::new(TimeseriesCell::new(unused)),
                histogram_sink: Arc::new(HistogramCell::new(Vec::new())),
                windows: Mutex::new(HashMap::new()),
                start: Instant::now(),
                last_tick_ms: AtomicU64::new(0),
            }),
        }
    }

    /// Limit the number of exported series, where every line of the output
    /// is one: a histogram is one per bucket and two more.
    ///
    /// A stat that would go past the limit is refused: it is not exported,
    /// what it is given is thrown away, it cannot be read back, and the
    /// registry keeps nothing for it.
    ///
    /// Two kinds of stat are refused earlier, so that there is always room
    /// for the request, blobstore and SQL stats of [`RESERVED_PREFIXES`],
    /// error counters that are first used late included:
    /// * series with a `repo` or `bookmark` label, at half of the limit;
    /// * those and every stat outside the reserved families together, at
    ///   three quarters of it.
    pub fn set_max_series(&self, max_series: usize) {
        self.shared.max_series.store(max_series, Ordering::Relaxed);
    }

    /// Number of exported series.
    pub fn series(&self) -> usize {
        self.shared.series.load(Ordering::Relaxed)
    }

    /// Times a stat was refused because of the limit. A stat used from
    /// several threads is refused once on each.
    pub fn refused(&self) -> u64 {
        self.shared.refused.load(Ordering::Relaxed)
    }

    /// Negative values given to stats that are exported as counters. They
    /// are left out of the exported value, which must not decrease.
    pub fn negative_samples(&self) -> u64 {
        self.shared.negative.count.load(Ordering::Relaxed)
    }

    /// How long ago [`Registry::tick`] last ran, once it has. The server's
    /// runtime calls it every second, so this grows when the runtime stalls.
    pub fn since_last_tick(&self) -> Option<Duration> {
        let last_ms = self.shared.last_tick_ms.load(Ordering::Relaxed);
        if last_ms == 0 {
            return None;
        }
        let now_ms = self.shared.start.elapsed().as_millis() as u64;
        Some(Duration::from_millis(now_ms.saturating_sub(last_ms)))
    }

    pub(crate) fn counter(&self, stat: &str) -> Arc<CounterCell> {
        let new = || Cell::Counter(Arc::new(CounterCell::new(self.shared.negative.clone())));
        match self.cell(COUNTER, stat, new) {
            Some(Cell::Counter(cell)) => cell,
            _ => self.shared.counter_sink.clone(),
        }
    }

    pub(crate) fn timeseries(
        &self,
        stat: &str,
        aggregations: &[AggregationType],
    ) -> Arc<TimeseriesCell> {
        let new = || {
            Cell::Timeseries(
                Arc::new(TimeseriesCell::new(self.shared.negative.clone())),
                TimeseriesExport::from_aggregations(aggregations),
            )
        };
        match self.cell(TIMESERIES, stat, new) {
            Some(Cell::Timeseries(cell, _)) => cell,
            _ => self.shared.timeseries_sink.clone(),
        }
    }

    /// `None` when the gauge is refused: a shared cell would read back as
    /// another gauge's value.
    pub(crate) fn gauge(&self, stat: &str) -> Option<Arc<GaugeCell>> {
        let new = || {
            Cell::Gauge(Arc::new(GaugeCell {
                value: AtomicI64::new(0),
                set: AtomicBool::new(false),
            }))
        };
        match self.cell(GAUGE, stat, new) {
            Some(Cell::Gauge(cell)) => Some(cell),
            _ => None,
        }
    }

    pub(crate) fn histogram(&self, stat: &str, bounds: Vec<i64>) -> Arc<HistogramCell> {
        let new = || Cell::Histogram(Arc::new(HistogramCell::new(bounds)));
        match self.cell(HISTOGRAM, stat, new) {
            Some(Cell::Histogram(cell)) => cell,
            _ => self.shared.histogram_sink.clone(),
        }
    }

    /// The cell of `stat`, created and exported on first use, or `None` if
    /// the limit refuses it. A stat keeps the definition it was first
    /// created with.
    fn cell(&self, stat_type: usize, stat: &str, new: impl FnOnce() -> Cell) -> Option<Cell> {
        if let Some(cell) =
            self.shared.inner.read().expect("poisoned lock").stats[stat_type].get(stat)
        {
            return Some(cell.clone());
        }
        // Everything that takes time happens before the lock is taken.
        let resolved = naming::resolve(stat);
        let cell = new();
        debug_assert_eq!(cell.stat_type(), stat_type);
        let kind = cell.kind();
        let cost = cell.samples();
        let from_data = resolved
            .labels
            .iter()
            .any(|(name, _)| DATA_LABELS.contains(name));
        let pool = if from_data {
            Pool::Data
        } else if RESERVED_PREFIXES
            .iter()
            .any(|prefix| stat.starts_with(prefix))
        {
            Pool::Reserved
        } else {
            Pool::Other
        };

        let mut inner = self.shared.inner.write().expect("poisoned lock");
        if let Some(cell) = inner.stats[stat_type].get(stat) {
            return Some(cell.clone());
        }
        let max = self.shared.max_series.load(Ordering::Relaxed);
        let fits = inner.series + cost <= max
            && (pool != Pool::Data || inner.data_series + cost <= max - max / 2)
            && (pool == Pool::Reserved || inner.unreserved_series + cost <= max - max / 4);
        if !fits {
            drop(inner);
            if self.shared.refused.fetch_add(1, Ordering::Relaxed) == 0 {
                tracing::warn!(
                    "Stats series limit of {} reached; {:?} and later new stats are not exported",
                    max,
                    stat,
                );
            }
            return None;
        }

        let mut attempt = 1;
        let family = loop {
            // A name that another family already writes gets a numeric suffix.
            let metric = match attempt {
                1 => resolved.metric.clone(),
                n => format!("{}_{}", resolved.metric, n),
            };
            let family = kind.family_name(&metric);
            let free = match inner.families.get(family.as_str()) {
                Some(existing) => {
                    existing.kind == kind && !existing.series.contains_key(&resolved.labels)
                }
                None => kind
                    .sample_names(&family)
                    .iter()
                    .all(|name| !inner.claimed.contains(name)),
            };
            if free {
                break family;
            }
            attempt += 1;
        };
        if !inner.families.contains_key(family.as_str()) {
            inner.claimed.extend(kind.sample_names(&family));
        }
        inner
            .families
            .entry(family.into())
            .or_insert_with(|| Family {
                kind,
                help: format!("Mononoke stat {}", resolved.origin).into(),
                series: BTreeMap::new(),
            })
            .series
            .insert(Arc::new(resolved.labels), cell.clone());
        inner.stats[stat_type].insert(stat.to_string(), cell.clone());
        inner.series += cost;
        if pool == Pool::Data {
            inner.data_series += cost;
        }
        if pool != Pool::Reserved {
            inner.unreserved_series += cost;
        }
        self.shared.series.store(inner.series, Ordering::Relaxed);
        Some(cell)
    }

    /// A reader for `<timeseries>.<aggregation>[.<seconds>]`, if `key` names
    /// an aggregation of a registered timeseries.
    pub(crate) fn derived_reader(&self, key: &str) -> Option<DerivedReader> {
        let (stat, aggregation, interval) = parse_derived(key)?;
        let cell =
            match self.shared.inner.read().expect("poisoned lock").stats[TIMESERIES].get(stat) {
                Some(Cell::Timeseries(cell, _)) => cell.clone(),
                _ => return None,
            };
        // An interval of zero reads the whole life of the timeseries.
        let window = match interval.filter(|secs| *secs > 0) {
            None => None,
            Some(secs) => {
                let mut windows = self.shared.windows.lock().expect("poisoned lock");
                let key = (stat.to_string(), secs);
                let window = match windows.get(&key) {
                    Some(window) => window.clone(),
                    // Rather no value than one over the wrong interval.
                    None if windows.len() >= MAX_WINDOWS => return None,
                    None => {
                        let window = Arc::new(Window::new(
                            cell.clone(),
                            Duration::from_secs(secs),
                            Instant::now(),
                        ));
                        windows.insert(key, window.clone());
                        window
                    }
                };
                Some(window)
            }
        };
        Some(DerivedReader {
            cell,
            aggregation,
            window,
        })
    }

    /// The gauge registered as `stat`, if one has been written.
    pub(crate) fn find_gauge(&self, stat: &str) -> Option<Arc<GaugeCell>> {
        match self.shared.inner.read().expect("poisoned lock").stats[GAUGE].get(stat)? {
            Cell::Gauge(cell) => Some(cell.clone()),
            _ => None,
        }
    }

    /// The current value of the counter registered as `stat`.
    pub(crate) fn read_counter(&self, stat: &str) -> Option<i64> {
        match self.shared.inner.read().expect("poisoned lock").stats[COUNTER].get(stat)? {
            Cell::Counter(cell) => Some(cell.get()),
            _ => None,
        }
    }

    /// Record history for windowed reads. Called about once a second by the
    /// stats aggregation task; cheap when called more often.
    pub fn tick(&self) {
        let now = Instant::now();
        let now_ms = now.duration_since(self.shared.start).as_millis() as u64;
        let last_ms = self.shared.last_tick_ms.load(Ordering::Relaxed);
        if now_ms < last_ms + TICK_INTERVAL.as_millis() as u64 {
            return;
        }
        if self
            .shared
            .last_tick_ms
            .compare_exchange(last_ms, now_ms, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let windows = self.shared.windows.lock().expect("poisoned lock");
        for window in windows.values() {
            window.record(now);
        }
    }

    /// Stat names the registry holds, of every type.
    #[cfg(test)]
    pub(crate) fn kept_names(&self) -> usize {
        let inner = self.shared.inner.read().expect("poisoned lock");
        inner.stats.iter().map(|stats| stats.len()).sum()
    }

    /// Every family, sorted by name. The lock is held only to copy
    /// references, not while the values are written out.
    pub(crate) fn snapshot(&self) -> Vec<FamilySnapshot> {
        let inner = self.shared.inner.read().expect("poisoned lock");
        inner
            .families
            .iter()
            .map(|(name, family)| FamilySnapshot {
                name: name.clone(),
                kind: family.kind,
                help: family.help.clone(),
                series: family
                    .series
                    .iter()
                    .map(|(labels, cell)| (labels.clone(), cell.clone()))
                    .collect(),
            })
            .collect()
    }
}

const MAX_EXACT_BUCKETS: u32 = 12;

/// Bucket bounds for a histogram defined with fixed-width buckets. Every
/// bound is one of the definition's own bucket boundaries; when there are
/// many, a 1-2-5 progression of them is kept.
pub fn linear_bounds(conf: &BucketConfig) -> Vec<i64> {
    if conf.width == 0 || conf.max <= conf.min {
        return default_bounds();
    }
    let (min, max, width) = (conf.min as i64, conf.max as i64, conf.width as i64);
    let buckets = (max - min + width - 1) / width;
    let mut bounds = Vec::new();
    if min > 0 {
        bounds.push(min);
    }
    if buckets <= MAX_EXACT_BUCKETS as i64 {
        bounds.extend((1..buckets).map(|k| min + k * width));
    } else {
        bounds.extend(
            progression()
                .take_while(|k| *k < buckets)
                .map(|k| min + k * width),
        );
    }
    bounds.push(max);
    bounds
}

/// Bucket bounds for stats that give no range: 1, 2, 5, 10, ... up to 10^9.
pub fn default_bounds() -> Vec<i64> {
    progression().take_while(|k| *k <= 1_000_000_000).collect()
}

/// 1, 2, 5, 10, 20, 50, ...
fn progression() -> impl Iterator<Item = i64> {
    (0u32..)
        .map_while(|exponent| 10i64.checked_pow(exponent))
        .flat_map(|decade| [1, 2, 5].map(move |step| step * decade))
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;

    #[mononoke::test]
    fn bounds_follow_the_definition() {
        let conf = |width, min, max| BucketConfig { width, min, max };
        assert_eq!(linear_bounds(&conf(10, 0, 50)), vec![10, 20, 30, 40, 50]);
        assert_eq!(
            linear_bounds(&conf(100, 0, 5000)),
            vec![100, 200, 500, 1000, 2000, 5000]
        );
        assert_eq!(
            linear_bounds(&conf(10, 0, 500)),
            vec![10, 20, 50, 100, 200, 500]
        );
        assert_eq!(
            linear_bounds(&conf(400, 0, 100_000)),
            vec![400, 800, 2000, 4000, 8000, 20_000, 40_000, 80_000, 100_000]
        );
        assert_eq!(linear_bounds(&conf(5, 100, 115)), vec![100, 105, 110, 115]);
        // Degenerate definitions fall back to the default layout.
        assert_eq!(linear_bounds(&conf(0, 0, 10)), default_bounds());
        assert_eq!(linear_bounds(&conf(1, 10, 10)), default_bounds());
        let large = linear_bounds(&conf(1, 0, u32::MAX));
        assert!(large.len() < 40, "{}", large.len());
        assert!(large.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[mononoke::test]
    fn default_bounds_span_nine_decades() {
        let bounds = default_bounds();
        assert_eq!(&bounds[..7], &[1, 2, 5, 10, 20, 50, 100]);
        assert_eq!(bounds.last(), Some(&1_000_000_000));
        assert_eq!(bounds.len(), 28);
    }

    #[mononoke::test]
    fn derived_keys_parse() {
        assert_eq!(
            parse_derived("a.b.sum.60"),
            Some(("a.b", Aggregation::Sum, Some(60)))
        );
        assert_eq!(
            parse_derived("a.avg"),
            Some(("a", Aggregation::Average, None))
        );
        assert_eq!(
            parse_derived("x.rate.600"),
            Some(("x", Aggregation::Rate, Some(600)))
        );
        assert_eq!(
            parse_derived("x.pct.5"),
            Some(("x", Aggregation::Percent, Some(5)))
        );
        assert_eq!(
            parse_derived("x.count"),
            Some(("x", Aggregation::Count, None))
        );
        assert_eq!(parse_derived("x.p99.60"), None);
        assert_eq!(parse_derived("plain"), None);
        assert_eq!(parse_derived("x.60"), None);
        assert_eq!(parse_derived("x.sum."), None);
    }

    fn timeseries_cell() -> Arc<TimeseriesCell> {
        Arc::new(TimeseriesCell::new(NegativeSamples::new(false)))
    }

    #[mononoke::test]
    fn window_without_ticks_does_not_claim_old_values() {
        let cell = timeseries_cell();
        let start = Instant::now();
        let at = |millis: u64| start + Duration::from_millis(millis);
        let window = Window::new(cell.clone(), Duration::from_secs(1), at(0));
        cell.add(100, 1);

        // Three seconds later, with no tick in between: a third of the time
        // since the last snapshot is inside the interval, so a third counts.
        assert_eq!(window.delta(at(3000)), (33, 0, Duration::from_secs(1)));
        assert_eq!(window.delta(at(3000)), (33, 0, Duration::from_secs(1)));
        // Once a snapshot from after the value exists, nothing counts.
        assert_eq!(window.delta(at(4100)), (0, 0, Duration::from_secs(1)));

        // A value added inside the interval counts in full.
        cell.add(40, 2);
        assert_eq!(window.delta(at(4600)), (40, 2, Duration::from_secs(1)));
        assert_eq!(window.delta(at(9000)).0, 0);
    }

    #[mononoke::test]
    fn window_covers_only_its_interval() {
        let cell = timeseries_cell();
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let window = Window::new(cell.clone(), Duration::from_secs(60), at(0));

        cell.add(10, 1);
        assert_eq!(window.delta(at(1)), (10, 1, Duration::from_secs(1)));

        // Ticks every second for two minutes, 5 added per second.
        for sec in 2..=120 {
            cell.add(5, 1);
            window.record(at(sec));
        }
        let (sum, count, elapsed) = window.delta(at(120));
        assert_eq!((sum, count), (300, 60));
        assert_eq!(elapsed, Duration::from_secs(60));
        assert!(window.snapshots.lock().unwrap().len() <= 62);

        // With no ticks, the window still drops what is older than the interval.
        let (sum, count, _) = window.delta(at(1000));
        assert_eq!((sum, count), (0, 0));
    }

    #[mononoke::test]
    fn aggregations_match_their_names() {
        let minute = Duration::from_secs(60);
        assert_eq!(aggregate(Aggregation::Sum, 120, 4, minute), 120);
        assert_eq!(aggregate(Aggregation::Count, 120, 4, minute), 4);
        assert_eq!(aggregate(Aggregation::Average, 120, 4, minute), 30);
        assert_eq!(aggregate(Aggregation::Rate, 120, 4, minute), 2);
        assert_eq!(aggregate(Aggregation::Percent, 3, 4, minute), 75);
        assert_eq!(aggregate(Aggregation::Average, 0, 0, minute), 0);
        assert_eq!(aggregate(Aggregation::Percent, 0, 0, minute), 0);
        assert_eq!(aggregate(Aggregation::Rate, 5, 1, Duration::ZERO), 5);
    }
}
