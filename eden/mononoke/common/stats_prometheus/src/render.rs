/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Prometheus text exposition format (version 0.0.4).

use std::fmt::Display;
use std::fmt::Write;

use crate::naming::Labels;
use crate::registry::Cell;
use crate::registry::FamilyKind;
use crate::registry::FamilySnapshot;
use crate::registry::Registry;
use crate::registry::TimeseriesExport;

/// Content type of the text this module writes.
pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

const SERIES: &str = "mononoke_stats_backend_series";
const REFUSED: &str = "mononoke_stats_backend_refused_stats_total";
const NEGATIVE: &str = "mononoke_stats_backend_negative_samples_total";
const SINCE_TICK: &str = "mononoke_stats_backend_seconds_since_aggregation";
pub(crate) const BUILD_INFO: &str = "mononoke_build_info";

/// Sample names written outside the stat families, which no stat may take.
pub(crate) const RESERVED_SAMPLE_NAMES: &[&str] =
    &[SERIES, REFUSED, NEGATIVE, SINCE_TICK, BUILD_INFO];

fn escape_help(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
}

fn escape_label_value(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
}

pub(crate) fn write_header(out: &mut String, name: &str, kind: &str, help: &str) {
    out.push_str("# HELP ");
    out.push_str(name);
    out.push(' ');
    escape_help(help, out);
    out.push_str("\n# TYPE ");
    out.push_str(name);
    out.push(' ');
    out.push_str(kind);
    out.push('\n');
}

/// Write one sample. `extra` is a trailing label, such as a bucket's `le`.
pub(crate) fn write_sample(
    out: &mut String,
    name: &str,
    labels: &[(&str, String)],
    extra: Option<(&str, &str)>,
    value: impl Display,
) {
    out.push_str(name);
    let mut labels = labels
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .chain(extra)
        .peekable();
    if labels.peek().is_some() {
        out.push('{');
        for (index, (name, value)) in labels.enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push_str(name);
            out.push_str("=\"");
            escape_label_value(value, out);
            out.push('"');
        }
        out.push('}');
    }
    let _ = writeln!(out, " {value}");
}

fn write_series(out: &mut String, family: &str, labels: &Labels, cell: &Cell) {
    match cell {
        Cell::Counter(cell) => write_sample(out, family, labels, None, cell.increase()),
        Cell::Timeseries(cell, TimeseriesExport::Sum) => {
            write_sample(out, family, labels, None, cell.increase())
        }
        Cell::Timeseries(cell, TimeseriesExport::Count) => {
            write_sample(out, family, labels, None, cell.count())
        }
        Cell::Timeseries(cell, TimeseriesExport::SumAndCount) => {
            write_sample(out, &format!("{family}_sum"), labels, None, cell.sum());
            write_sample(out, &format!("{family}_count"), labels, None, cell.count());
        }
        Cell::Gauge(cell) => {
            if let Some(value) = cell.get() {
                write_sample(out, family, labels, None, value);
            }
        }
        Cell::Histogram(cell) => {
            let bucket = format!("{family}_bucket");
            let counts = cell.bucket_counts();
            let mut cumulative = 0u64;
            for (bound, count) in cell.bounds().iter().zip(&counts) {
                cumulative += count;
                write_sample(
                    out,
                    &bucket,
                    labels,
                    Some(("le", &bound.to_string())),
                    cumulative,
                );
            }
            cumulative += counts.last().copied().unwrap_or(0);
            write_sample(out, &bucket, labels, Some(("le", "+Inf")), cumulative);
            write_sample(out, &format!("{family}_sum"), labels, None, cell.sum());
            // The same total as the +Inf bucket, as the format requires.
            write_sample(out, &format!("{family}_count"), labels, None, cumulative);
        }
    }
}

fn write_family(out: &mut String, family: &FamilySnapshot) {
    let start = out.len();
    write_header(out, &family.name, family.kind.type_name(), &family.help);
    let header_end = out.len();
    for (labels, cell) in &family.series {
        write_series(out, &family.name, labels, cell);
    }
    if out.len() == header_end {
        // Only gauges that were never set: leave the family out.
        out.truncate(start);
    }
}

impl Registry {
    /// Append every stat family, sorted by name, and the registry's own
    /// metrics.
    pub fn render(&self, out: &mut String) {
        for family in self.snapshot() {
            write_family(out, &family);
        }
        write_header(
            out,
            SERIES,
            FamilyKind::Gauge.type_name(),
            "Series the stats backend exports: every line of a stat counts.",
        );
        write_sample(out, SERIES, &[], None, self.series());
        write_header(
            out,
            REFUSED,
            FamilyKind::Counter.type_name(),
            "Times a stat was refused because the series limit was reached.",
        );
        write_sample(out, REFUSED, &[], None, self.refused());
        write_header(
            out,
            NEGATIVE,
            FamilyKind::Counter.type_name(),
            "Negative values left out of stats that are exported as counters.",
        );
        write_sample(out, NEGATIVE, &[], None, self.negative_samples());
        if let Some(since_tick) = self.since_last_tick() {
            write_header(
                out,
                SINCE_TICK,
                FamilyKind::Gauge.type_name(),
                "Seconds since the server's runtime last aggregated stats, which it does every second.",
            );
            write_sample(out, SINCE_TICK, &[], None, since_tick.as_secs_f64());
        }
    }
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;

    #[mononoke::test]
    fn samples_are_escaped() {
        let mut out = String::new();
        write_header(&mut out, "m", "gauge", "a\\b\nc");
        write_sample(
            &mut out,
            "m",
            &[("repo", "a\"b\\c\nd".to_string())],
            Some(("le", "+Inf")),
            7,
        );
        write_sample(&mut out, "m", &[], None, -1.5);
        assert_eq!(
            out,
            "# HELP m a\\\\b\\nc\n# TYPE m gauge\nm{repo=\"a\\\"b\\\\c\\nd\",le=\"+Inf\"} 7\nm -1.5\n"
        );
    }
}
