//! This module owns the public tracing setup API (`build_otel_layer_from_config`) and
//! a lightweight `TelemetryContext` for explicit propagation without relying on global
//! OpenTelemetry state.
//!
//! It also re-exports the OTEL types used across crates to avoid deep dependency chains.

pub mod error;
pub mod external_wait;
pub mod logging;
pub mod metrics;
pub mod propagation;
pub mod request_scope;
pub mod traces;
pub mod utils;

use crate::config::telemetry::tracing::TracingPropagationConfig;
use crate::config::telemetry::TelemetryConfig;
use crate::config::{
    log::{LogFormat, LoggingConfig},
    HiveRouterConfig,
};
use crate::telemetry::{
    error::TelemetryError,
    logging::{
        format_json::RouterJsonFormat,
        format_text::RouterTextFormat,
        targets,
        utils::{create_ignore_otel_filter, create_targets_filter, DynLayer},
    },
    metrics::{build_meter_provider_from_config, PrometheusRuntimeConfig},
    traces::set_tracing_enabled,
    utils::http::normalize_route_path,
};
use opentelemetry::metrics::Meter;
use opentelemetry::propagation::{Injector, TextMapCompositePropagator, TextMapPropagator};
use opentelemetry::trace::{SpanContext, TraceContextExt, TraceFlags, TracerProvider};
use opentelemetry::{InstrumentationScope, KeyValue};
use opentelemetry_sdk::{trace::IdGenerator, Resource};
use std::env;
use std::sync::Arc;
use tracing::{warn, Subscriber};
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::registry::LookupSpan;

use crate::telemetry::logging::request_id::RequestIdentifierExtractor;
use crate::telemetry::metrics::Metrics;
use crate::telemetry::propagation::HeaderMapInjector;
use crate::telemetry::traces::{
    build_trace_provider, hive_trace_context::RouteGraphqlDocumentsToHive, InProcessTracing,
};

use ntex::web::{self};
use ntex::web::{App, HttpResponse, HttpServer};
use opentelemetry::{
    global::{set_meter_provider, set_tracer_provider},
    metrics::MeterProvider,
    propagation::Extractor,
};
use opentelemetry_sdk::{
    metrics::SdkMeterProvider,
    trace::{RandomIdGenerator, SdkTracerProvider},
};
use prometheus::{Encoder, TextEncoder};
use std::{io::IsTerminal, str::FromStr, sync::Mutex};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::{
    filter::{FilterExt, ParseError},
    fmt::time::UtcTime,
    Registry,
};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
use tracing_subscriber::{EnvFilter, Layer};
use utils::resolve_string_map;

pub struct HeaderExtractor<'a>(pub &'a ntex::http::HeaderMap);

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|value| value.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0
            .keys()
            .map(|value| value.as_str())
            .collect::<Vec<_>>()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TelemetryInitError {
    #[error(transparent)]
    TelemetryError(#[from] TelemetryError),
    #[error("failed to initialize prometheus server: {0}")]
    PrometheusServerError(#[from] std::io::Error),
    #[error("failed to initialize env-filter logger: {0}")]
    EnvFilter(#[from] tracing_subscriber::filter::ParseError),
}

pub struct Telemetry {
    pub traces_provider: Option<SdkTracerProvider>,
    pub metrics_provider: Option<SdkMeterProvider>,
    pub prometheus: Option<PrometheusRuntime>,
    pub context: TelemetryContext,
    /// `None` when the router doesn't install its own logging, as when it's embedded.
    pub logging_writer_guard: Option<tracing_appender::non_blocking::WorkerGuard>,
}

pub enum PrometheusRuntime {
    Attached(PrometheusAttached),
    Detached {
        registry: prometheus::Registry,
        endpoint: String,
        server: ntex::server::Server,
        handle: Mutex<tokio::task::JoinHandle<()>>,
    },
}

#[derive(Clone)]
pub struct PrometheusAttached {
    pub registry: prometheus::Registry,
    pub endpoint: String,
}

impl PrometheusRuntime {
    async fn shutdown(&self) {
        match self {
            PrometheusRuntime::Attached { .. } => {}
            PrometheusRuntime::Detached { server, .. } => {
                server.stop(true).await;
            }
        }
    }

    pub fn to_attached(&self) -> Option<PrometheusAttached> {
        match self {
            PrometheusRuntime::Attached(attached) => Some(attached.clone()),
            _ => None,
        }
    }
}

impl Telemetry {
    /// Sets up the global tracing subscriber including logging and OpenTelemetry.
    pub fn init_global(config: &HiveRouterConfig) -> Result<Self, TelemetryInitError> {
        let id_generator = RandomIdGenerator::default();
        let resource = build_resource(&config.telemetry)?;
        let scope = build_scope();
        let otel_layer_result = build_otel_layer_from_config(
            &config.telemetry,
            id_generator,
            scope.clone(),
            resource.clone(),
        )?;
        let metrics_result = build_meter_provider_from_config(&config.telemetry, resource)?;

        let (otel_layer, tracer_provider) = if let Some((layer, provider)) = otel_layer_result {
            set_tracing_enabled(true);
            set_tracer_provider(provider.clone());
            (Some(layer), Some(provider))
        } else {
            set_tracing_enabled(false);
            (None, None)
        };

        let (metrics_provider, prometheus_config) = if let Some(metrics_setup) = metrics_result {
            set_meter_provider(metrics_setup.provider.clone());
            (Some(metrics_setup.provider), metrics_setup.prometheus)
        } else {
            (None, None)
        };

        let (logging_layer, stdout_guard) = init_logging::<Registry>(&config.log)?;
        let registry = tracing_subscriber::registry()
            .with(logging_layer)
            .with(otel_layer);

        registry.init();

        // datadog replaces the sdk sampler, so defer its parent decision during extraction
        // when parent-based sampling is disabled
        let context = TelemetryContext::from_propagation_config_with_meter(
            &config.telemetry.tracing.propagation,
            &config.log,
            metrics_provider
                .as_ref()
                .map(|provider| provider.meter_with_scope(scope)),
            config.telemetry.tracing.has_enabled_datadog()
                && !config.telemetry.tracing.collect.parent_based_sampler,
        );

        let prometheus = create_prometheus_runtime(config, prometheus_config.as_ref())?;

        Ok(Self {
            traces_provider: tracer_provider,
            metrics_provider,
            prometheus,
            context,
            logging_writer_guard: Some(stdout_guard),
        })
    }

    /// Initializes telemetry for a router embedded in another application, without touching
    /// any process-wide state: no tracing subscriber, no global tracer or meter provider.
    ///
    /// The router's logs go to whatever subscriber the host application installed. Router
    /// metrics are still exported, through the router's own meter. Trace exporters and the
    /// Prometheus endpoint aren't supported yet and are skipped with a warning.
    ///
    /// Whether the router creates spans isn't decided here: the switch for that is
    /// process-wide, and other routers may run in the process. Each in-process operation
    /// carries its own setting, see `InProcessTracing`.
    pub fn init_embedded(config: &HiveRouterConfig) -> Result<Self, TelemetryInitError> {
        if config.telemetry.is_tracing_enabled() {
            warn!(
                target: targets::TELEMETRY,
                "trace exporters aren't supported for an embedded router yet, skipping them"
            );
        }

        let resource = build_resource(&config.telemetry)?;
        let scope = build_scope();
        let metrics_result = build_meter_provider_from_config(&config.telemetry, resource)?;
        if metrics_result
            .as_ref()
            .is_some_and(|setup| setup.prometheus.is_some())
        {
            warn!(
                target: targets::TELEMETRY,
                "the Prometheus endpoint isn't supported for an embedded router yet, skipping it"
            );
        }

        let metrics_provider = metrics_result.map(|setup| setup.provider);
        let context = TelemetryContext::from_propagation_config_with_meter(
            &config.telemetry.tracing.propagation,
            &config.log,
            metrics_provider
                .as_ref()
                .map(|provider| provider.meter_with_scope(scope)),
            // no Datadog tracer runs embedded, so nothing replaces the sampler
            false,
        );

        Ok(Self {
            traces_provider: None,
            metrics_provider,
            prometheus: None,
            context,
            logging_writer_guard: None,
        })
    }

    /// Initializes telemetry for cases where the subscriber should not be set globally.
    /// Used only for tests because of the global static MAX_LEVEL in tracing, which makes it
    /// impossible to have concurrent telemetry-enabled and telemetry-disabled tests without
    /// affecting each other.
    #[cfg(feature = "testing")]
    pub fn init_testing_subscriber(
        config: &HiveRouterConfig,
    ) -> Result<(Self, impl tracing::Subscriber), TelemetryInitError> {
        Self::init_testing_subscriber_with_writer(config, std::io::sink)
    }

    /// Initializes a test subscriber with a second log destination.
    /// Logs go to stdout like in production and are also copied to `log_writer`
    /// synchronously, so a test can read the logs of exactly this router.
    #[cfg(feature = "testing")]
    pub fn init_testing_subscriber_with_writer<W>(
        config: &HiveRouterConfig,
        log_writer: W,
    ) -> Result<(Self, impl tracing::Subscriber), TelemetryInitError>
    where
        W: for<'w> tracing_subscriber::fmt::MakeWriter<'w> + Send + Sync + 'static,
    {
        let resource = build_resource(&config.telemetry)?;
        let scope = build_scope();
        let otel_layer_result = build_otel_layer_from_config(
            &config.telemetry,
            RandomIdGenerator::default(),
            scope.clone(),
            resource.clone(),
        )?;
        let metrics_result = build_meter_provider_from_config(&config.telemetry, resource)?;

        let (otel_layer, tracer_provider) = match otel_layer_result {
            Some((layer, provider)) => {
                set_tracing_enabled(true);
                (Some(layer), Some(provider))
            }
            None => {
                // skip disabling tracing when config has no telemetry enabled.
                // set_tracing_enabled() writes to a global static atomic (MAX_LEVEL). when
                // runnin no-telemetry tests, it will disable span creation process-wide and
                // break any concurrent yes-telemetry tests that expect traces.
                //
                // yeah this is hacky but it's necessary because of the MAX_LEVEL global static,
                // if we were to make MAX_LEVEL thread-local, it would hurt performance and
                // the only place we need MAX_LEVEL to be thread-local is in tests...
                //
                // instead, we simply leave the MAX_LEVEL untouched, even when telemetry is disabled.
                // this has no impact because when telemetry is disabled, the otel_layer will be None
                // and wont create or export any traces/spans
                //
                // set_tracing_enabled(false);
                (None, None)
            }
        };

        let meter = metrics_result
            .as_ref()
            .map(|setup| setup.provider.meter_with_scope(scope));
        // match the datadog extraction behavior used by global initialization
        let context = TelemetryContext::from_propagation_config_with_meter(
            &config.telemetry.tracing.propagation,
            &config.log,
            meter,
            config.telemetry.tracing.has_enabled_datadog()
                && !config.telemetry.tracing.collect.parent_based_sampler,
        );

        let (logging_layer, logging_writer_guard) =
            init_logging_with_writer::<Registry, _>(&config.log, |stdout| {
                tracing_subscriber::fmt::writer::MakeWriterExt::and(stdout, log_writer)
            })?;

        let subscriber = tracing_subscriber::Registry::default()
            .with(logging_layer)
            .with(otel_layer);

        let prometheus_config = metrics_result
            .as_ref()
            .and_then(|setup| setup.prometheus.as_ref());
        let prometheus = create_prometheus_runtime(config, prometheus_config)?;

        Ok((
            Self {
                traces_provider: tracer_provider,
                metrics_provider: metrics_result.map(|setup| setup.provider),
                prometheus,
                context,
                logging_writer_guard: Some(logging_writer_guard),
            },
            subscriber,
        ))
    }

    pub async fn graceful_shutdown(&self) {
        use tokio::task::spawn_blocking;

        let tracer = self.traces_provider.clone();
        let meter_provider = self.metrics_provider.clone();
        let shutdown_tracer = spawn_blocking(|| {
            if let Some(provider) = tracer {
                tracing::debug!(
                    target: targets::TELEMETRY,
                    layer = "provider",
                    "shutdown scheduled"
                );

                let _ = provider.force_flush();
                let _ = provider.shutdown();

                tracing::info!(
                    target: targets::TELEMETRY,
                    layer = "provider",
                    "shutdown completed"
                );
            }
        });

        let shutdown_prometheus = async {
            if let Some(runtime) = &self.prometheus {
                tracing::debug!(
                    target: targets::TELEMETRY,
                    layer = "prometheus",
                    "shutdown scheduled"
                );
                runtime.shutdown().await;
                tracing::info!(
                    target: targets::TELEMETRY,
                    layer = "prometheus",
                    "shutdown completed"
                );
            }
        };

        let shutdown_metrics = spawn_blocking(|| {
            if let Some(provider) = meter_provider {
                tracing::debug!(
                    target: targets::TELEMETRY,
                    layer = "metrics",
                    "shutdown scheduled"
                );
                let _ = provider.force_flush();
                let _ = provider.shutdown();
                tracing::info!(
                    target: targets::TELEMETRY,
                    layer = "metrics",
                    "shutdown completed"
                );
            }
        });

        let _ = tokio::join!(shutdown_tracer, shutdown_metrics, shutdown_prometheus);
    }
}

fn create_prometheus_runtime(
    config: &HiveRouterConfig,
    prometheus_config: Option<&PrometheusRuntimeConfig>,
) -> Result<Option<PrometheusRuntime>, TelemetryInitError> {
    let Some(prometheus_config) = prometheus_config else {
        return Ok(None);
    };

    let registry = prometheus_config.registry.clone();
    let router_port = config.port();
    let port = prometheus_config.port.unwrap_or(router_port);
    let same_listener = router_port == port;

    if same_listener {
        return Ok(Some(PrometheusRuntime::Attached(PrometheusAttached {
            registry: registry.clone(),
            endpoint: normalize_route_path(&prometheus_config.path),
        })));
    }

    let path = prometheus_config.path.clone();
    let path_for_log = prometheus_config.path.clone();

    let registry_for_result = registry.clone();
    let path_for_result = path.clone();

    let listen_address = (config.host(), port);
    let server = HttpServer::new(async move |_| {
        let registry = registry.clone();
        App::new()
            .service(
                web::resource(path.as_str())
                    .route(web::get().to(async move || build_metrics_response(&registry))),
            )
            .default_service(web::to(async || HttpResponse::NotFound()))
    })
    .workers(1)
    // unpinned like the main server, otherwise this worker shares its core with main worker 0
    .affinity(ntex::server::Affinity::Disabled)
    .disable_signals()
    .bind(listen_address, ntex::SharedCfg::default());

    let server = {
        let server = server?;
        server.run()
    };

    tracing::info!(
        target: targets::TELEMETRY,
        layer = "metrics",
        port = %port,
        path = %path_for_log,
        "Prometheus metrics server started"
    );

    let server_for_result = server.clone();
    let handle = tokio::spawn(async move {
        if let Err(err) = server.await {
            tracing::error!(
                target: targets::TELEMETRY,
                layer = "metrics",
                error = ?err,
                "Prometheus metrics server failed"
            );
        }
    });

    Ok(Some(PrometheusRuntime::Detached {
        registry: registry_for_result,
        endpoint: path_for_result,
        server: server_for_result,
        handle: Mutex::new(handle),
    }))
}

pub(crate) fn build_metrics_response(registry: &prometheus::Registry) -> HttpResponse {
    let encoder = TextEncoder::new();
    let metric_families = registry.gather();
    let mut buffer = Vec::new();

    if let Err(err) = encoder.encode(&metric_families, &mut buffer) {
        tracing::error!(
            target: targets::TELEMETRY,
            layer = "metrics",
            error = ?err,
            "failed to encode metrics"
        );

        return HttpResponse::InternalServerError()
            .body(format!("failed to encode metrics: {err}"));
    }

    HttpResponse::Ok()
        .content_type(encoder.format_type())
        .body(buffer)
}

pub fn init_logging<S>(config: &LoggingConfig) -> Result<(DynLayer<S>, WorkerGuard), ParseError>
where
    S: tracing::Subscriber
        + for<'span> tracing_subscriber::registry::LookupSpan<'span>
        + Send
        + Sync,
{
    init_logging_with_writer(config, |stdout| stdout)
}

/// Builds the logging layer that writes to stdout through a non-blocking writer.
///
/// `writer` receives that stdout writer and returns the writer the layer uses, so
/// callers can wrap it (tests also copy the logs elsewhere).
fn init_logging_with_writer<S, W>(
    config: &LoggingConfig,
    writer: impl FnOnce(tracing_appender::non_blocking::NonBlocking) -> W,
) -> Result<(DynLayer<S>, WorkerGuard), ParseError>
where
    S: tracing::Subscriber
        + for<'span> tracing_subscriber::registry::LookupSpan<'span>
        + Send
        + Sync,
    W: for<'w> tracing_subscriber::fmt::MakeWriter<'w> + Send + Sync + 'static,
{
    let stdout_stream = std::io::stdout();
    let is_terminal = stdout_stream.is_terminal();
    let (stdout_writer, stdout_guard) =
        tracing_appender::non_blocking::NonBlockingBuilder::default()
            .lossy(false)
            .finish(stdout_stream);
    let writer = writer(stdout_writer);
    // one filter, not three stacked `with_filter`s: stacked, the outermost one (which takes
    // everything) decides what `enabled!` says and the level hint is lost, so every
    // `debug!` was built and dropped late, and the request summary was collected at any level
    let filter = create_targets_filter(&config.level, config.log_internals)
        .and(
            EnvFilter::from_str(config.env_filter_str())?
                .add_directive(config.level.as_str().parse()?),
        )
        .and(create_ignore_otel_filter());
    let stdout_layer = tracing_subscriber::fmt::layer();
    let timer = UtcTime::rfc_3339();

    let layer = match config.format {
        LogFormat::Json => stdout_layer
            .event_format(RouterJsonFormat)
            .with_writer(writer)
            .with_filter(filter)
            .boxed(),
        LogFormat::Text => {
            let compact = tracing_subscriber::fmt::format::Format::default()
                .compact()
                .with_thread_ids(false)
                .with_timer(timer)
                .with_target(true)
                .with_ansi(is_terminal);

            stdout_layer
                .event_format(RouterTextFormat(compact))
                .with_writer(writer)
                .with_filter(filter)
                .boxed()
        }
    };

    Ok((layer, stdout_guard))
}

/// Context for telemetry operations that doesn't rely on global state.
#[derive(Clone)]
pub struct TelemetryContext {
    propagator: Option<Arc<TextMapCompositePropagator>>,
    // datadog owns its sampler and normally inherits remote decisions before applying its policy
    // this switches remote decisions to deferred when parent_based_sampler is false
    defer_parent_sampling_decision: bool,
    pub metrics: Arc<Metrics>,
    meter: Option<Meter>,
    pub logging_correlation_extractor: RequestIdentifierExtractor,
}

impl TelemetryContext {
    /// Creates a telemetry context from tracing propagation config
    pub fn from_propagation_config(
        telemetry_config: &TracingPropagationConfig,
        log_config: &LoggingConfig,
    ) -> Self {
        Self::from_propagation_config_with_meter(telemetry_config, log_config, None, false)
    }

    pub fn from_propagation_config_with_meter(
        telemetry_config: &TracingPropagationConfig,
        log_config: &LoggingConfig,
        meter: Option<Meter>,
        defer_parent_sampling_decision: bool,
    ) -> Self {
        #[allow(deprecated)]
        use opentelemetry_jaeger_propagator::Propagator as JaegerPropagator;
        use opentelemetry_sdk::propagation::{BaggagePropagator, TraceContextPropagator};
        #[allow(deprecated)]
        use opentelemetry_zipkin::Propagator as B3Propagator;

        let mut propagators: Vec<Box<dyn TextMapPropagator + Send + Sync>> = Vec::new();

        if telemetry_config.trace_context {
            propagators.push(Box::new(TraceContextPropagator::new()));
        }

        if telemetry_config.baggage {
            propagators.push(Box::new(BaggagePropagator::new()));
        }

        if telemetry_config.b3 {
            warn!(target = targets::TELEMETRY, "Zipkin exporter is deprecated. Use the OTLP exporter instead. Refer to https://zipkin.io/pages/architecture.html for Zipkin's native OTLP support.");
            #[allow(deprecated)]
            propagators.push(Box::new(B3Propagator::new()));
        }

        if telemetry_config.jaeger {
            warn!(target = targets::TELEMETRY, "Jaeger propagation format is deprecated. Use W3C TraceContext propagation instead. See https://www.jaegertracing.io/sdk-migration/#propagation-format");
            #[allow(deprecated)]
            propagators.push(Box::new(JaegerPropagator::new()));
        }

        let metrics = Arc::new(Metrics::new(meter.as_ref()));

        let logging_correlation_extractor =
            RequestIdentifierExtractor::new(log_config.correlation.clone());

        if propagators.is_empty() {
            return Self {
                propagator: None,
                defer_parent_sampling_decision,
                metrics,
                meter,
                logging_correlation_extractor,
            };
        }

        Self {
            propagator: Some(Arc::new(TextMapCompositePropagator::new(propagators))),
            defer_parent_sampling_decision,
            metrics,
            meter,
            logging_correlation_extractor,
        }
    }

    pub fn inject_context<I>(&self, injector: &mut I)
    where
        I: Injector,
    {
        use tracing_opentelemetry::OpenTelemetrySpanExt;

        if let Some(propagator) = &self.propagator {
            let current_context = tracing::Span::current().context();
            // An operation that runs in-process may have no trace here: the router's spans
            // are off and the application has none, or the application records its spans
            // with an OpenTelemetry version the router can't read. The trace its headers
            // name is continued then.
            if !current_context.span().span_context().is_valid()
                && InProcessTracing::with_parent(|parent| {
                    propagator.inject_context(parent, injector)
                })
                .is_some()
            {
                return;
            }
            propagator.inject_context(&current_context, injector);
        }
    }

    pub fn inject_context_into_http_headers(&self, headers: &mut http::HeaderMap) {
        self.inject_context(&mut HeaderMapInjector::from(headers));
    }

    pub fn extract_context<E>(&self, extractor: &E) -> opentelemetry::Context
    where
        E: opentelemetry::propagation::Extractor,
    {
        if let Some(propagator) = &self.propagator {
            let context = propagator.extract(extractor);
            let span = context.span();
            let parent = span.span_context();

            // datadog normally inherits this decision before applying collect.sampling and its
            // own rules. 0x02 defers that decision to the datadog sampler instead.
            // not officially documented, but is a crate public const:
            // https://github.com/DataDog/dd-trace-rs/blob/0a455eff98accfc42110a2c367c899d333281367/datadog-opentelemetry/src/text_map_propagator.rs#L26
            if self.defer_parent_sampling_decision && parent.is_remote() && parent.is_valid() {
                // replace only the flags; trace identity, remote status, and trace state stay intact
                return context.with_remote_span_context(SpanContext::new(
                    parent.trace_id(),
                    parent.span_id(),
                    TraceFlags::new(0x02),
                    true,
                    parent.trace_state().clone(),
                ));
            }
            context
        } else {
            opentelemetry::Context::new()
        }
    }

    /// Returns true if this context has a propagator configured
    pub fn is_enabled(&self) -> bool {
        self.propagator.is_some()
    }

    pub fn meter(&self) -> Option<&Meter> {
        self.meter.as_ref()
    }
}

pub fn build_otel_layer_from_config<S, I>(
    config: &TelemetryConfig,
    id_generator: I,
    scope: InstrumentationScope,
    resource: Resource,
) -> Result<Option<(impl Layer<S> + Send + Sync + 'static, SdkTracerProvider)>, TelemetryError>
where
    S: Subscriber + for<'span> LookupSpan<'span> + Send + Sync + 'static,
    I: IdGenerator + 'static,
{
    if !config.is_tracing_enabled() {
        return Ok(None);
    }

    let traces_provider = build_trace_provider(config, id_generator, resource.clone())?;
    let tracer = traces_provider.tracer_with_scope(scope);
    let route_graphql_documents_to_hive = RouteGraphqlDocumentsToHive {
        enabled: config
            .hive
            .as_ref()
            .is_some_and(|config| config.tracing.enabled),
    };
    let traces_layer = tracing_opentelemetry::layer()
        .with_tracer(tracer)
        .with_tracked_inactivity(false)
        .with_location(false)
        .with_threads(false)
        // Drop events from tracing macros (info!, error!, etc.),
        // but accept those from span.add_event()
        .with_filter(filter_fn(|metadata| {
            metadata.is_span() && *metadata.level() <= tracing::Level::INFO
        }))
        .and_then(route_graphql_documents_to_hive);

    Ok(Some((traces_layer, traces_provider)))
}

pub fn build_scope() -> InstrumentationScope {
    InstrumentationScope::builder("graphql-hive.router")
        .with_version(env!("CARGO_PKG_VERSION"))
        .build()
}

pub fn build_resource(config: &TelemetryConfig) -> Result<Resource, TelemetryError> {
    let resolved_attributes =
        resolve_string_map(&config.resource.attributes, "resource attribute")?;

    let mut resource_attributes: Vec<_> = resolved_attributes
        .into_iter()
        .map(|(k, v)| KeyValue::new(k, v))
        .collect();

    if !resource_attributes
        .iter()
        .any(|kv| kv.key.as_str() == "service.name")
    {
        resource_attributes.push(KeyValue::new("service.name", "hive-router"));
    }

    Ok(Resource::builder()
        .with_attributes(resource_attributes)
        .build())
}

#[cfg(test)]
mod in_process_tracing_tests {
    use std::collections::HashMap;

    use opentelemetry::trace::TracerProvider;
    use opentelemetry_sdk::trace::SdkTracerProvider;
    use tracing::Level;
    use tracing_subscriber::layer::SubscriberExt;

    use super::TelemetryContext;
    use crate::telemetry::traces::{is_level_enabled, InProcessTracing, WithInProcessTracing};

    const PASSED_TRACE_ID: &str = "0af7651916cd43dd8448eb211c80319c";

    fn telemetry_context() -> TelemetryContext {
        TelemetryContext::from_propagation_config(&Default::default(), &Default::default())
    }

    /// What `Router::execute` sets for an operation whose headers name a trace.
    fn in_process(context: &TelemetryContext, spans: bool) -> InProcessTracing {
        let headers = HashMap::from([(
            "traceparent".to_string(),
            format!("00-{PASSED_TRACE_ID}-b7ad6b7169203331-01"),
        )]);
        InProcessTracing {
            spans,
            parent: context.extract_context(&headers),
        }
    }

    fn injected_traceparent(context: &TelemetryContext) -> Option<String> {
        let mut headers = HashMap::<String, String>::new();
        context.inject_context(&mut headers);
        headers.remove("traceparent")
    }

    #[tokio::test]
    async fn an_operation_decides_its_own_spans() {
        let context = telemetry_context();

        async { assert!(!is_level_enabled(Level::INFO)) }
            .with_in_process_tracing(in_process(&context, false))
            .await;

        async {
            assert!(is_level_enabled(Level::INFO));
            assert!(!is_level_enabled(Level::DEBUG));
        }
        .with_in_process_tracing(in_process(&context, true))
        .await;
    }

    #[tokio::test]
    async fn injects_nothing_without_a_trace() {
        assert_eq!(injected_traceparent(&telemetry_context()), None);
    }

    #[tokio::test]
    async fn injects_the_passed_trace_when_the_current_span_has_none() {
        let context = telemetry_context();
        let traceparent = async { injected_traceparent(&context) }
            .with_in_process_tracing(in_process(&context, false))
            .await;

        assert_eq!(
            traceparent,
            Some(format!("00-{PASSED_TRACE_ID}-b7ad6b7169203331-01"))
        );
    }

    #[tokio::test]
    async fn injects_the_current_span_over_the_passed_trace() {
        let context = telemetry_context();
        // an application whose spans the router can read: same OpenTelemetry versions
        let provider = SdkTracerProvider::builder().build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("application")));

        let traceparent = async {
            tracing::subscriber::with_default(subscriber, || {
                let span = tracing::info_span!("application request");
                let _entered = span.enter();
                injected_traceparent(&context)
            })
        }
        .with_in_process_tracing(in_process(&context, false))
        .await
        .expect("a trace is injected");

        assert!(traceparent.starts_with("00-"), "{traceparent}");
        assert!(!traceparent.contains(PASSED_TRACE_ID), "{traceparent}");
    }
}
