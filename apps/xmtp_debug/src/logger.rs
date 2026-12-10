//! Logger for the CLI
use std::io::IsTerminal;
use std::path::PathBuf;

use clap_verbosity_flag::{InfoLevel, Verbosity};
use color_eyre::eyre;
use owo_colors::OwoColorize;
use tracing::Dispatch;
use tracing::{Event, Subscriber};
use tracing_error::ErrorLayer;
use tracing_log::LogTracer;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::{EnvFilter, prelude::*};
use tracing_subscriber::{
    Layer,
    fmt::{FmtContext, FormatEvent, FormatFields, format, format::Writer},
    registry::LookupSpan,
};
use xmtp_logging::filter_directive;

use crate::args::{LogFormat, LogOptions};

/// Comma-separated EnvFilter directives appended to file-log filter. Bypasses RUST_LOG override.
const FILE_LOG_EXTRA_ENV: &str = "XDBG_FILE_LOG_EXTRA";

#[derive(Default)]
pub struct Logger {
    log_format: LogFormat,
    otel_endpoint: Option<String>,
    telemetry_guard: Option<xmtp_logging::TelemetryGuard>,
    json: bool,
    show_fields: bool,
    human: bool,
    logfmt: bool,
    verbosity: Verbosity<InfoLevel>,
    trace_openmls_kv: bool,
    guards: Vec<tracing_appender::non_blocking::WorkerGuard>,
}

impl<'a> From<&'a LogOptions> for Logger {
    fn from(options: &'a LogOptions) -> Self {
        Self {
            log_format: options.log_format.clone(),
            otel_endpoint: options.otel_endpoint.clone(),
            telemetry_guard: None,
            json: options.json,
            logfmt: options.logfmt,
            show_fields: options.show_fields,
            verbosity: options.verbose,
            human: options.human,
            trace_openmls_kv: options.trace_openmls_kv,
            guards: Vec::new(),
        }
    }
}

impl Logger {
    pub fn init(&mut self) -> eyre::Result<()> {
        let Logger {
            ref log_format,
            ref otel_endpoint,
            ref mut telemetry_guard,
            show_fields,
            json,
            human,
            logfmt,
            ref verbosity,
            trace_openmls_kv,
            ref mut guards,
        } = *self;

        let verbosity = verbosity.tracing_level_filter();

        // prefer `RUST_LOG` variable if set
        // otherwise passed-in level filter
        let app_filter = || {
            EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                EnvFilter::builder()
                    .parse(format!("xdbg={verbosity},welcome_debug=trace"))
                    .expect("filter is static")
            })
        };
        let file_filter = || {
            let mut filter = filter_directive(&verbosity.to_string());
            filter = filter.add_directive(
                format!("openmls={verbosity}")
                    .parse()
                    .expect("static directive must be correct"),
            );
            filter =
                filter.add_directive("xdbg=error".to_string().parse().expect("static directive"));
            filter = filter.add_directive(
                format!("healthcheck={verbosity}")
                    .parse()
                    .expect("static directive"),
            );
            filter = filter.add_directive("welcome_debug=trace".parse().expect("static directive"));
            if trace_openmls_kv {
                filter = filter.add_directive(
                    format!("{}=trace", xmtp_configuration::OPENMLS_KV_TARGET)
                        .parse()
                        .expect("static directive must be correct"),
                );
            }
            if let Ok(extra) = std::env::var(FILE_LOG_EXTRA_ENV) {
                for piece in extra.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    match piece.parse() {
                        Ok(directive) => filter = filter.add_directive(directive),
                        Err(e) => eprintln!(
                            "warning: ignoring invalid {FILE_LOG_EXTRA_ENV} directive {piece:?}: {e}"
                        ),
                    }
                }
            }
            filter
        };
        // capture logs as tracing events from crates which use `log` (openmls)
        LogTracer::init()?;

        let subscriber = guarded_registry();
        let now = chrono::Local::now();
        let log_file_name = PathBuf::from(format!("./{}-xdbg", now));

        // Stdout layer: JSON for containers, human-readable with TTY-gated ANSI for terminals
        let use_json_stdout = matches!(log_format, LogFormat::Json);

        let subscriber = subscriber
            .with(use_json_stdout.then(|| {
                tracing_subscriber::fmt::layer()
                    .json()
                    .with_filter(app_filter())
            }))
            .with((!use_json_stdout).then(|| {
                human_layer(
                    app_filter(),
                    true,
                    std::io::stdout,
                    std::io::stdout().is_terminal(),
                )
            }))
            .with(json.then(|| {
                let mut json = log_file_name.clone();
                json.set_extension("json");
                let file = std::fs::File::create_new(json).unwrap();
                let (appender, guard) = tracing_appender::non_blocking(file);
                guards.push(guard);
                tracing_subscriber::fmt::layer()
                    .json()
                    .with_writer(appender)
                    .with_filter(file_filter())
            }))
            // Fields are enabled only if `show_fields` is true
            .with(human.then(|| {
                let mut human = log_file_name.clone();
                human.set_extension("log");
                let file = std::fs::File::create_new(human).unwrap();
                let (appender, guard) = tracing_appender::non_blocking(file);
                guards.push(guard);
                human_layer(file_filter(), show_fields, appender, false)
            }))
            .with(logfmt.then(|| {
                let mut logfmt = log_file_name.clone();
                logfmt.set_extension("logfmt");
                let file = std::fs::File::create_new(logfmt).unwrap();
                let (appender, guard) = tracing_appender::non_blocking(file);
                guards.push(guard);
                tracing_logfmt::builder()
                    .layer()
                    .with_writer(appender)
                    .with_filter(file_filter())
            }));

        let telemetry = otel_endpoint
            .as_ref()
            .map(|endpoint| {
                xmtp_logging::init(xmtp_logging::TelemetryConfig {
                    endpoint: Some(endpoint.clone()),
                    logs: false,
                    ..Default::default()
                })
            })
            .transpose()?;
        let layers = telemetry.map(|(trace, logs, guard)| {
            *telemetry_guard = Some(guard);
            vec![trace.boxed(), logs]
        });
        let subscriber = subscriber.with(layers);
        let _ = tracing::dispatcher::set_global_default(Dispatch::new(subscriber));
        Ok(())
    }
}

/// The registry every xdbg output layer is added to. `RUST_LOG` and
/// `openmls={verbosity}` can enable OpenMLS TRACE, which prints group contexts
/// and so group roots; the guard drops those events whatever a layer's filter
/// says.
// implements: GMOD-042
fn guarded_registry() -> impl Subscriber + for<'a> LookupSpan<'a> {
    tracing_subscriber::registry()
        .with(xmtp_logging::group_context_guard())
        .with(ErrorLayer::default())
}

fn human_layer<S, W>(
    filter: EnvFilter,
    show_fields: bool,
    writer: W,
    terminal: bool,
) -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    let layer = tracing_subscriber::fmt::layer().without_time();
    // On a terminal keep the formatter's NO_COLOR-aware default.
    let layer = if terminal {
        layer
    } else {
        layer.with_ansi(false)
    };
    let layer = layer.map_event_format(|_| PrettyTarget).fmt_fields({
        let fun = format::debug_fn(move |writer, field, value| {
            match (field.name(), show_fields, writer.has_ansi_escapes()) {
                ("message", _, true) => write!(writer, "{:?}", value.white()),
                ("message", _, false) => write!(writer, "{value:?}"),
                (_, true, true) => write!(writer, "{} {:?}", field.bold(), value.white()),
                (_, true, false) => write!(writer, "{field} {value:?}"),
                _ => Ok(()),
            }
        });
        if show_fields {
            fun.delimited("\n\t")
        } else {
            fun.delimited("")
        }
    });

    layer.with_writer(writer).with_filter(filter)
}

pub struct PrettyTarget;
impl<S, N> FormatEvent<S, N> for PrettyTarget
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    // Required method
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        if writer.has_ansi_escapes() {
            let target = event.metadata().target();
            match event.metadata().level().as_str() {
                "ERROR" => write!(&mut writer, "{} ", target.red().bold())?,
                "WARN" => write!(&mut writer, "{} ", target.yellow().bold())?,
                "INFO" => write!(&mut writer, "{} ", target.green().bold())?,
                "DEBUG" => write!(&mut writer, "{} ", target.blue().bold())?,
                "TRACE" => write!(&mut writer, "{} ", target.purple().bold())?,
                _ => (),
            }
        } else {
            write!(&mut writer, "{} ", event.metadata().target())?;
        }

        ctx.format_fields(writer.by_ref(), event)?;

        writeln!(writer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[xmtp_common::test(unwrap_try = true)]
    fn redirected_human_output_has_no_ansi_in_fields_or_message() {
        let capture = Capture::default();
        let writer = capture.clone();
        let layer = human_layer(EnvFilter::new("info"), true, move || writer.clone(), false);
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), || {
            tracing::info!(target: "xdbg", count = 42, "completed");
        });
        let output = String::from_utf8(capture.0.lock().unwrap().clone())?;
        for expected in ["xdbg", "count 42", "completed"] {
            assert!(output.contains(expected), "{output:?}");
        }
        assert!(!output.contains('\x1b'), "{output:?}");
    }

    /// An output layer whose filter enables every OpenMLS TRACE event, as
    /// `RUST_LOG=trace` or `-vvvv` does, still never writes a group context.
    // verifies: GMOD-042
    #[xmtp_common::test(unwrap_try = true)]
    fn output_layers_never_write_group_context_traces() {
        let capture = Capture::default();
        let writer = capture.clone();
        let layer = tracing_subscriber::fmt::layer()
            .with_writer(move || writer.clone())
            .with_filter(EnvFilter::new("trace"));
        tracing::subscriber::with_default(guarded_registry().with(layer), || {
            tracing::trace!(target: "openmls::schedule", "schedule context");
            tracing::trace!(target: "openmls::ciphersuite::kdf_label", "kdf label context");
            tracing::trace!(target: "openmls::group", "group trace");
        });
        let output = String::from_utf8(capture.0.lock().unwrap().clone())?;
        assert!(output.contains("group trace"), "{output}");
        assert!(!output.contains("schedule context"), "{output}");
        assert!(!output.contains("kdf label context"), "{output}");
    }
}
