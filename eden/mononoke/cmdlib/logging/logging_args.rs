/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::io::IsTerminal;
use std::str::FromStr;

use anyhow::Result;
use cached_config::ConfigStore;
use clap::ArgAction;
use clap::Args;
use clap::ValueEnum;
use clap::builder::PossibleValuesParser;
use fbinit::FacebookInit;
use observability::ObservabilityContext;
use panichandler::Fate;
use tracing::Dispatch;
use tracing::Event;
use tracing::Subscriber;
use tracing_glog::FormatLevelChars;
use tracing_glog::Glog;
use tracing_glog::GlogFields;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::filter;
use tracing_subscriber::filter::Directive;
use tracing_subscriber::fmt::FmtContext;
use tracing_subscriber::fmt::FormatEvent;
use tracing_subscriber::fmt::FormatFields;
use tracing_subscriber::fmt::FormattedFields;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::format;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;

const LOG_LEVEL_NAMES: [&str; 6] = ["OFF", "ERROR", "WARN", "INFO", "DEBUG", "TRACE"];
const DEFAULT_TRACING_LEVEL: filter::LevelFilter = filter::LevelFilter::INFO;

/// Command line arguments for tracing/logging configuration
#[derive(Args, Debug)]
pub struct LoggingArgs {
    /// Configure tracing to output in test format
    #[clap(long)]
    pub tracing_test_format: bool,

    /// Print debug output
    ///
    /// Equivalent to --log-level=DEBUG.
    #[clap(long, global = true)]
    pub debug: bool,

    /// Log level to use
    #[clap(long, conflicts_with = "debug", value_parser = PossibleValuesParser::new(&LOG_LEVEL_NAMES), global = true, overrides_with = "log_level")]
    pub log_level: Option<String>,

    /// Log level to use for C++ logging
    #[clap(long, conflicts_with = "debug", value_parser = PossibleValuesParser::new(&LOG_LEVEL_NAMES), global = true, overrides_with = "cxx_log_level")]
    pub cxx_log_level: Option<String>,

    /// Deprecated: Logview category (no longer used, accepted for compatibility)
    #[clap(long, hide = true)]
    pub logview_category: Option<String>,

    /// Fate of the process when a panic happens
    #[clap(long, value_enum, default_value_t=PanicFate::Abort)]
    pub panic_fate: PanicFate,

    /// Whether to instantiate ObservabilityContext::Dynamic, which reads
    /// logging levels from configerator. Overwrites --log-level or --debug
    // For compatibility with existing usage, this arg takes value,
    // for example `--with-dynamic-observability=true`.
    #[clap(long, default_value_t = false, value_name = "BOOL", action = ArgAction::Set)]
    pub with_dynamic_observability: bool,

    /// Format of the process log on stderr: glog-style text lines, or one
    /// JSON object per line
    #[cfg(not(fbcode_build))]
    #[clap(long, value_enum, default_value_t = LogFormat::Glog, conflicts_with = "tracing_test_format")]
    pub log_format: LogFormat,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[clap(rename_all = "lower")]
pub enum LogFormat {
    Glog,
    Json,
}

#[derive(ValueEnum, Clone, Copy, Debug)]
#[clap(rename_all = "lower")]
pub enum PanicFate {
    None,
    Continue,
    Exit,
    Abort,
}

// Override trace and debug levels use to use `V` as this is what
// is expected by the log parser.  See: https://fburl.com/code/qeburjh0
const GLOG_FORMAT_LEVEL_CHARS: FormatLevelChars = FormatLevelChars {
    trace: "V",
    debug: "V",
    ..FormatLevelChars::const_default()
};

impl LoggingArgs {
    fn log_format(&self) -> LogFormat {
        #[cfg(not(fbcode_build))]
        {
            self.log_format
        }
        #[cfg(fbcode_build)]
        {
            LogFormat::Glog
        }
    }

    fn setup_panic_handler(&self) {
        // Set the panic handler up here. Not really relevant to logger other than it emits output
        // when things go wrong. This writes directly to stderr as coredumper expects.
        // TODO: separate the panic handler out from logging
        let fate = match self.panic_fate {
            PanicFate::None => None,
            PanicFate::Continue => Some(Fate::Continue),
            PanicFate::Exit => Some(Fate::Exit(101)),
            PanicFate::Abort => Some(Fate::Abort),
        };
        if let Some(fate) = fate {
            panichandler::set_panichandler(fate);
        }
    }

    fn setup_tracing(&self, fb: FacebookInit) -> Result<()> {
        self.setup_panic_handler();

        let default_level = if self.debug {
            Some(filter::LevelFilter::DEBUG)
        } else {
            match &self.log_level {
                Some(log_level_str) => Some(filter::LevelFilter::from_str(log_level_str)?),
                None => None,
            }
        };

        #[cfg(fbcode_build)]
        if let Some(log_level_str) = &self.cxx_log_level {
            let level = filter::LevelFilter::from_str(log_level_str)?;
            crate::glog::set_glog_log_level(fb, level.into())?;
        } else {
            crate::glog::set_glog_log_level(
                fb,
                default_level.unwrap_or(DEFAULT_TRACING_LEVEL).into(),
            )?;
        }
        #[cfg(not(fbcode_build))]
        let _ = fb;

        // Make sure noisy dependencies don't pollute the logs
        let mut builtins: Vec<Directive> = vec![
            "fb303_core::server=WARN".parse()?,
            "overload_protection::capacity=WARN".parse()?,
            "hyper::proto=WARN".parse()?,
            "runtime=WARN".parse()?,
            "tokio=WARN".parse()?,
            "edenapi::client=WARN".parse()?,
            // Artillery annotations are trace data, not log lines.
            format!("{}=OFF", artillery_http_ext::TRACING_TARGET).parse()?,
        ];

        if self.tracing_test_format {
            // Suppress startup info logs from mononoke_configs in test mode.
            // These are useful in production but noise in integration tests
            // where every foreground CLI command would emit them.
            builtins.push("mononoke_configs=WARN".parse()?);

            // Suppress futures_watchdog "Slow poll()" warnings in test mode.
            // The 500ms default poll threshold is borderline for blobstore and
            // repo construction on loaded devservers/ondemand hosts, so these
            // fire nondeterministically and break `.t` output comparisons.
            builtins.push("futures_watchdog=ERROR".parse()?);
        }

        let filter = match std::env::var("RUST_LOG") {
            Ok(env) if !env.is_empty() => {
                // EnvFilter doesn't offer an API that lets us merge our own directives with the ones from
                // the environment; it's either/or. Let's just concatenate them manually.
                let directives = builtins
                    .iter()
                    .map(|d| d.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                let all = {
                    // The order of precedence is: built-in, environment, command-line
                    let mut all = vec![directives, env];
                    if let Some(default_level) = default_level {
                        all.push(default_level.to_string());
                    }
                    all
                }
                .join(",");

                EnvFilter::builder()
                    .with_default_directive(DEFAULT_TRACING_LEVEL.into())
                    .parse(all)
            }
            _ => Ok({
                // The order of precedence is: built-in, command-line
                if let Some(default_level) = default_level {
                    builtins.push(default_level.into());
                }

                builtins.into_iter().fold(
                    EnvFilter::builder()
                        .with_default_directive(DEFAULT_TRACING_LEVEL.into())
                        .parse("")?,
                    |filter, directive| filter.add_directive(directive),
                )
            }),
        }?;

        // Called per branch rather than hoisted: the branches build different
        // subscriber types, and the layer is generic over that type.
        if self.tracing_test_format {
            let event_format = TestFormatter {};

            let log_layer = tracing_subscriber::fmt::layer()
                .event_format(event_format)
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .with_filter(filter);

            let subscriber = tracing_subscriber::registry().with(log_layer);
            tracing::dispatcher::set_global_default(dispatch_with_optional_layer(
                subscriber,
                artillery_http_ext::tracing_layer(fb),
            ))?;
        } else if self.log_format() == LogFormat::Json {
            let log_layer = json_layer(std::io::stderr).with_filter(filter);

            let subscriber = tracing_subscriber::registry().with(log_layer);
            tracing::dispatcher::set_global_default(dispatch_with_optional_layer(
                subscriber,
                artillery_http_ext::tracing_layer(fb),
            ))?;
        } else {
            let event_format = Glog::default()
                .with_timer(tracing_glog::LocalTime::default())
                .with_format_level_chars(&GLOG_FORMAT_LEVEL_CHARS)
                .with_span_names(false)
                .with_target(true);
            let log_layer = tracing_subscriber::fmt::layer()
                .event_format(event_format)
                .fmt_fields(GlogFields::default())
                .with_writer(std::io::stderr)
                .with_ansi(std::io::stderr().is_terminal())
                .with_filter(filter);

            let subscriber = tracing_subscriber::registry().with(log_layer);
            tracing::dispatcher::set_global_default(dispatch_with_optional_layer(
                subscriber,
                artillery_http_ext::tracing_layer(fb),
            ))?;
        }

        // Configure legacy logging (at ERROR or above) to go to tracing.
        let stdlog_level_filter = log::LevelFilter::Error;
        tracing_log::LogTracer::builder()
            .with_max_level(stdlog_level_filter)
            .init()?;
        log::set_max_level(stdlog_level_filter);

        Ok(())
    }

    pub fn create_observability_context(
        &self,
        config_store: &ConfigStore,
    ) -> Result<ObservabilityContext> {
        if self.with_dynamic_observability {
            Ok(ObservabilityContext::new(config_store)?)
        } else {
            Ok(ObservabilityContext::new_static(config_store))
        }
    }

    pub fn setup_logging(&self, fb: FacebookInit) -> Result<()> {
        self.setup_tracing(fb)
    }
}

/// One JSON object per line: `timestamp` (RFC 3339, UTC), `level`, `target`,
/// the event's fields with its text as `message`, and the fields of the
/// span it happened in as `span`.
fn json_layer<S, W>(writer: W) -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'a> MakeWriter<'a> + 'static,
{
    tracing_subscriber::fmt::layer()
        .json()
        .flatten_event(true)
        .with_current_span(true)
        .with_span_list(false)
        .with_writer(writer)
}

/// Adds `layer` only when present; a `None` layer breaks the per-layer filtering beneath it.
fn dispatch_with_optional_layer<S>(
    subscriber: S,
    layer: Option<Box<dyn Layer<S> + Send + Sync>>,
) -> Dispatch
where
    S: Subscriber + Send + Sync + 'static,
{
    match layer {
        Some(layer) => Dispatch::new(subscriber.with(layer)),
        None => Dispatch::new(subscriber),
    }
}

pub struct TestFormatter;

impl<S, N> FormatEvent<S, N> for TestFormatter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: format::Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        write!(&mut writer, "[{}] ", event.metadata().level())?;

        if let Some(scope) = ctx.event_scope() {
            for span in scope.from_root() {
                // Ignore well-known spans with per-request data that is not useful in tests.
                if span.name() == "request_info" {
                    continue;
                }

                write!(writer, "[{}", span.name())?;

                let ext = span.extensions();
                if let Some(fields) = &ext.get::<FormattedFields<N>>() {
                    if !fields.is_empty() {
                        write!(writer, "{{{fields}}}")?;
                    }
                }

                write!(writer, "] ")?;
            }
        }

        ctx.field_format().format_fields(writer.by_ref(), event)?;

        writeln!(writer)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use clap::Parser;
    use mononoke_macros::mononoke;
    use tracing_subscriber::Registry;
    use tracing_subscriber::filter::Filtered;
    use tracing_subscriber::layer::Context;
    use tracing_subscriber::layer::Layered;

    use super::*;

    #[derive(Parser, Debug)]
    struct TestCli {
        #[clap(flatten)]
        logging: LoggingArgs,
    }

    #[mononoke::test]
    fn repeated_log_level_last_wins() {
        let cli = TestCli::try_parse_from(["test", "--log-level", "INFO", "--log-level", "OFF"])
            .expect("repeated --log-level should parse");
        assert_eq!(cli.logging.log_level.as_deref(), Some("OFF"));
    }

    #[cfg(not(fbcode_build))]
    #[mononoke::test]
    fn log_format_defaults_to_glog() {
        let cli = TestCli::try_parse_from(["test"]).expect("no flags should parse");
        assert_eq!(cli.logging.log_format(), LogFormat::Glog);
        let cli = TestCli::try_parse_from(["test", "--log-format", "json"])
            .expect("--log-format json should parse");
        assert_eq!(cli.logging.log_format(), LogFormat::Json);
        assert!(TestCli::try_parse_from(["test", "--log-format", "xml"]).is_err());
        assert!(
            TestCli::try_parse_from(["test", "--log-format", "json", "--tracing-test-format"])
                .is_err()
        );
    }

    /// Held by tests that install a dispatcher: one that is live on another
    /// thread changes which callsites tracing considers enabled.
    static DISPATCHER_TESTS: Mutex<()> = Mutex::new(());

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("poisoned lock").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[mononoke::test]
    fn json_format_writes_one_object_per_line() {
        let _guard = DISPATCHER_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::registry().with(json_layer(move || writer.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("plain message");
            let span = tracing::info_span!("request", repo = "repo\"with\nnewline");
            let _guard = span.enter();
            tracing::warn!(attempt = 2, "multi\nline \"quoted\" message");
        });

        let output = String::from_utf8(captured.0.lock().expect("poisoned lock").clone())
            .expect("log output is UTF-8");
        let lines: Vec<serde_json::Value> = output
            .lines()
            .map(|line| serde_json::from_str(line).expect("each line is a JSON object"))
            .collect();
        assert_eq!(lines.len(), 2, "{output}");
        assert_eq!(lines[0]["level"], "INFO");
        assert_eq!(lines[0]["message"], "plain message");
        assert!(lines[0]["target"].is_string());
        let timestamp = lines[0]["timestamp"].as_str().expect("timestamp");
        assert!(
            timestamp.ends_with('Z') && timestamp.contains('T'),
            "{timestamp}"
        );
        assert_eq!(lines[1]["level"], "WARN");
        assert_eq!(lines[1]["message"], "multi\nline \"quoted\" message");
        assert_eq!(lines[1]["attempt"], 2);
        assert_eq!(lines[1]["span"]["name"], "request");
        assert_eq!(lines[1]["span"]["repo"], "repo\"with\nnewline");
    }

    #[mononoke::test]
    fn repeated_cxx_log_level_last_wins() {
        let cli =
            TestCli::try_parse_from(["test", "--cxx-log-level", "INFO", "--cxx-log-level", "OFF"])
                .expect("repeated --cxx-log-level should parse");
        assert_eq!(cli.logging.cxx_log_level.as_deref(), Some("OFF"));
    }

    struct CountEvents(Arc<AtomicUsize>);

    impl<S: Subscriber> Layer<S> for CountEvents {
        fn on_event(&self, _event: &Event<'_>, _ctx: Context<'_, S>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    type LogSubscriber = Layered<Filtered<CountEvents, EnvFilter, Registry>, Registry>;

    /// Returns whether a rejected INFO check passes, and how many of two later WARNs are logged.
    fn check_then_warn_twice(
        layer: Option<Box<dyn Layer<LogSubscriber> + Send + Sync>>,
    ) -> (bool, usize) {
        let log_events = Arc::new(AtomicUsize::new(0));
        let log_layer =
            CountEvents(log_events.clone()).with_filter(EnvFilter::new("info,quiet=warn"));
        let dispatch =
            dispatch_with_optional_layer(tracing_subscriber::registry().with(log_layer), layer);
        let info_enabled = tracing::dispatcher::with_default(&dispatch, || {
            let info_enabled = tracing::enabled!(target: "quiet", tracing::Level::INFO);
            tracing::warn!(target: "quiet", "first");
            tracing::warn!(target: "quiet", "second");
            info_enabled
        });
        (info_enabled, log_events.load(Ordering::Relaxed))
    }

    #[mononoke::fbinit_test]
    fn optional_layer_preserves_log_filtering(fb: FacebookInit) {
        let _guard = DISPATCHER_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(check_then_warn_twice(None), (false, 2));
        assert_eq!(
            check_then_warn_twice(artillery_http_ext::tracing_layer(fb)),
            (false, 2)
        );

        let extra_events = Arc::new(AtomicUsize::new(0));
        let extra_layer = CountEvents(extra_events.clone()).with_filter(filter::LevelFilter::WARN);
        assert_eq!(
            check_then_warn_twice(Some(Box::new(extra_layer))),
            (false, 2)
        );
        assert_eq!(extra_events.load(Ordering::Relaxed), 2);
    }
}
