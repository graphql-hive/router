//! https://opentelemetry.io/docs/specs/semconv/http/http-metrics

use std::{sync::Arc, time::Duration};

use opentelemetry::{metrics::Histogram, metrics::Meter, metrics::UpDownCounter, KeyValue};

use crate::telemetry::metrics::capture::Capture;
#[cfg(debug_assertions)]
use crate::telemetry::metrics::catalog::debug_assert_attrs;
use crate::telemetry::metrics::catalog::{labels, names, values};
use crate::telemetry::utils::http::{HttpMethodAsStr, HttpUriAsStr, HttpVersionAsStr};

struct HttpClientInstruments {
    request_duration: Option<Histogram<f64>>,
    active_requests: Option<UpDownCounter<i64>>,
    request_body_size: Option<Histogram<u64>>,
    response_body_size: Option<Histogram<u64>>,
}

impl HttpClientInstruments {
    fn is_enabled(&self) -> bool {
        self.request_duration.is_some()
            || self.active_requests.is_some()
            || self.request_body_size.is_some()
            || self.response_body_size.is_some()
    }
}

pub type HttpClientRequestStateCapture<'a> = Capture<HttpClientRequestState<'a>>;

pub struct HttpClientRequestState<'a> {
    instruments: &'a HttpClientInstruments,
    _active_request_guard: HttpClientActiveRequestGuard<'a>,
    method: &'static str,
    identity: HttpClientIdentity,
    status_code: Option<u16>,
    scheme: &'static str,
    protocol_version: &'static str,
    request_body_size: u64,
}

pub struct HttpClientActiveRequestGuard<'a> {
    instruments: &'a HttpClientInstruments,
    method: &'static str,
    identity: HttpClientIdentity,
    scheme: &'static str,
}

#[derive(Clone)]
struct HttpClientIdentity {
    authority: Option<(Arc<str>, u16)>,
    subgraph: Option<Arc<str>>,
    source: Option<Arc<str>>,
}

impl HttpClientIdentity {
    fn add_attributes(&self, attrs: &mut Vec<KeyValue>) {
        if let Some((host, port)) = &self.authority {
            attrs.push(KeyValue::new(labels::SERVER_ADDRESS, host.clone()));
            attrs.push(KeyValue::new(labels::SERVER_PORT, i64::from(*port)));
        }
        if let Some(name) = &self.subgraph {
            attrs.push(KeyValue::new(labels::SUBGRAPH_NAME, name.clone()));
        }
        if let Some(name) = &self.source {
            attrs.push(KeyValue::new(labels::CONNECTOR_SOURCE_NAME, name.clone()));
        }
    }
}

pub struct HttpClientMetrics {
    instruments: HttpClientInstruments,
}

impl HttpClientMetrics {
    pub fn new(meter: Option<&Meter>) -> Self {
        let request_duration = meter.map(|meter| {
            meter
                .f64_histogram(names::HTTP_CLIENT_REQUEST_DURATION)
                .with_unit("s")
                .with_description("Duration of HTTP client requests")
                .build()
        });

        let request_body_size = meter.map(|meter| {
            meter
                .u64_histogram(names::HTTP_CLIENT_REQUEST_BODY_SIZE)
                .with_unit("By")
                .with_description("Size of HTTP client request bodies")
                .build()
        });

        let response_body_size = meter.map(|meter| {
            meter
                .u64_histogram(names::HTTP_CLIENT_RESPONSE_BODY_SIZE)
                .with_unit("By")
                .with_description("Size of HTTP client response bodies")
                .build()
        });

        let active_requests = meter.map(|meter| {
            meter
                .i64_up_down_counter(names::HTTP_CLIENT_ACTIVE_REQUESTS)
                .with_unit("{request}")
                .with_description("Number of active HTTP client requests")
                .build()
        });

        Self {
            instruments: HttpClientInstruments {
                request_duration,
                active_requests,
                request_body_size,
                response_body_size,
            },
        }
    }

    pub fn capture_request<'a, T>(
        &'a self,
        request: &http::Request<T>,
        body_size: u64,
        subgraph_name: Option<&str>,
    ) -> Capture<HttpClientRequestState<'a>> {
        let scheme = request.uri().scheme_static_str();
        let server_address = request.uri().host().unwrap_or("unknown");
        let server_port =
            request
                .uri()
                .port_u16()
                .unwrap_or_else(|| if scheme == "https" { 443 } else { 80 });
        self.capture_attributed(
            request,
            body_size,
            subgraph_name,
            None,
            Some((server_address, server_port)),
        )
    }

    pub(crate) fn capture_attributed<'a, T>(
        &'a self,
        request: &http::Request<T>,
        body_size: u64,
        subgraph: Option<&str>,
        source: Option<&str>,
        authority: Option<(&str, u16)>,
    ) -> Capture<HttpClientRequestState<'a>> {
        if !self.instruments.is_enabled() {
            return Capture::disabled();
        }
        let method = request.method().as_static_str();
        let scheme = request.uri().scheme_static_str();
        let identity = HttpClientIdentity {
            authority: authority.map(|(host, port)| (Arc::from(host), port)),
            subgraph: subgraph.map(Arc::from),
            source: source.map(Arc::from),
        };
        Capture::enabled(HttpClientRequestState {
            instruments: &self.instruments,
            _active_request_guard: self.active_request_started(method, scheme, identity.clone()),
            method,
            identity,
            scheme,
            protocol_version: request.version().as_static_str(),
            request_body_size: body_size,
            status_code: None,
        })
    }

    fn active_request_started(
        &self,
        method: &'static str,
        scheme: &'static str,
        identity: HttpClientIdentity,
    ) -> HttpClientActiveRequestGuard<'_> {
        if let Some(counter) = &self.instruments.active_requests {
            let attrs = active_request_attributes(method, scheme, &identity);
            #[cfg(debug_assertions)]
            debug_assert_attrs(names::HTTP_CLIENT_ACTIVE_REQUESTS, &attrs);
            counter.add(1, &attrs);
        }

        HttpClientActiveRequestGuard {
            instruments: &self.instruments,
            method,
            identity,
            scheme,
        }
    }
}

impl Capture<HttpClientRequestState<'_>> {
    pub fn finish(
        &mut self,
        response_body_size: u64,
        transport_duration: Duration,
        graphql_response_status: values::GraphQLResponseStatus,
        error_type: Option<&'static str>,
    ) {
        self.record(
            Some(response_body_size),
            error_type,
            transport_duration,
            Some(graphql_response_status),
            true,
        );
    }

    pub fn finish_error(&mut self, error_type: &'static str, transport_duration: Duration) {
        self.record(
            None,
            Some(error_type),
            transport_duration,
            Some(values::GraphQLResponseStatus::Error),
            true,
        );
    }

    pub fn set_status_code(&mut self, status_code: u16) {
        if let Some(state) = self.as_mut() {
            state.status_code = Some(status_code);
        }
    }

    pub(crate) fn record_connector_response_head(&mut self, status: u16, version: http::Version) {
        if let Some(state) = self.as_mut() {
            state.status_code = Some(status);
            state.protocol_version = version.as_static_str();
        }
    }

    pub(crate) fn finish_connector(
        &mut self,
        size: Option<u64>,
        duration: Duration,
        error: Option<&'static str>,
    ) {
        self.record(size, error, duration, None, error.is_none());
    }

    fn record(
        &mut self,
        response_body_size: Option<u64>,
        error_type: Option<&str>,
        transport_duration: Duration,
        graphql_response_status: Option<values::GraphQLResponseStatus>,
        record_http_status_as_error: bool,
    ) {
        let Some(state) = self.as_mut() else {
            return;
        };

        let mut attributes = vec![
            KeyValue::new(labels::HTTP_REQUEST_METHOD, state.method),
            KeyValue::new(labels::NETWORK_PROTOCOL_NAME, "http"),
            KeyValue::new(labels::NETWORK_PROTOCOL_VERSION, state.protocol_version),
            KeyValue::new(labels::URL_SCHEME, state.scheme),
        ];
        state.identity.add_attributes(&mut attributes);
        if let Some(status) = graphql_response_status {
            attributes.push(KeyValue::new(
                labels::GRAPHQL_RESPONSE_STATUS,
                status.as_str(),
            ));
        }

        if let Some(status_code) = state.status_code {
            attributes.push(KeyValue::new(
                labels::HTTP_RESPONSE_STATUS_CODE,
                status_code as i64,
            ));

            if status_code >= 400 && record_http_status_as_error {
                attributes.push(KeyValue::new(labels::ERROR_TYPE, status_code as i64));
            }
        }

        if let Some(error_type) = error_type {
            attributes.push(KeyValue::new(labels::ERROR_TYPE, error_type.to_string()));
        }

        if let Some(histogram) = &state.instruments.request_duration {
            #[cfg(debug_assertions)]
            debug_assert_attrs(names::HTTP_CLIENT_REQUEST_DURATION, &attributes);
            histogram.record(transport_duration.as_secs_f64(), &attributes);
        }

        if let Some(histogram) = &state.instruments.request_body_size {
            #[cfg(debug_assertions)]
            debug_assert_attrs(names::HTTP_CLIENT_REQUEST_BODY_SIZE, &attributes);
            histogram.record(state.request_body_size, &attributes);
        }

        if let Some(histogram) = &state.instruments.response_body_size {
            #[cfg(debug_assertions)]
            debug_assert_attrs(names::HTTP_CLIENT_RESPONSE_BODY_SIZE, &attributes);
            // The OTel's semconv does not specify whether
            // to record the response body size as 0,
            // when a connection error happens.
            // It's up to the implementation.
            histogram.record(response_body_size.unwrap_or(0), &attributes);
        }
    }
}

impl Drop for HttpClientActiveRequestGuard<'_> {
    fn drop(&mut self) {
        if let Some(counter) = &self.instruments.active_requests {
            let attrs = active_request_attributes(self.method, self.scheme, &self.identity);
            #[cfg(debug_assertions)]
            debug_assert_attrs(names::HTTP_CLIENT_ACTIVE_REQUESTS, &attrs);
            counter.add(-1, &attrs);
        }
    }
}

fn active_request_attributes(
    method: &'static str,
    scheme: &'static str,
    identity: &HttpClientIdentity,
) -> Vec<KeyValue> {
    let mut attrs = vec![
        KeyValue::new(labels::HTTP_REQUEST_METHOD, method),
        KeyValue::new(labels::URL_SCHEME, scheme),
    ];
    identity.add_attributes(&mut attrs);
    attrs
}
