use bytes::Bytes;
use http::Request;
use http_body_util::Full;
use hyper::body::Body;
use tracing::{field::Empty, info_span, Level, Span};

use super::{http_request::HttpClientRequestSpan, kind::HiveSpanKind, otel_int, TARGET_NAME};
use crate::telemetry::{
    traces::{disabled_span, is_level_enabled},
    utils::http::{HttpMethodAsStr, HttpUriAsStr, HttpVersionAsStr},
};

pub(crate) fn operation_span(subgraph: &str, source: Option<&str>, coordinate: &str) -> Span {
    if !is_level_enabled(Level::INFO) {
        return disabled_span();
    }
    info_span!(target: TARGET_NAME, "graphql.connector.operation",
        "hive.kind" = HiveSpanKind::GraphQLConnectorOperation.as_str(),
        "otel.kind" = "Internal",
        "hive.graphql.subgraph.name" = subgraph,
        "connector.source.name" = source,
        "connector.coordinate" = coordinate,
        "hive.graphql.error.count" = Empty,
    )
}

impl HttpClientRequestSpan {
    pub(crate) fn for_connector(
        request: &Request<Full<Bytes>>,
        subgraph: &str,
        source: Option<&str>,
        template: &str,
        safe_authority: Option<(&str, u16)>,
    ) -> Self {
        if !is_level_enabled(Level::INFO) {
            return Self {
                span: disabled_span(),
            };
        }
        let span = info_span!(target: TARGET_NAME, "http.client",
            "hive.kind" = HiveSpanKind::HttpClientRequest.as_str(),
            "otel.kind" = "Client",
            "otel.status_code" = Empty,
            "error.type" = Empty,
            "server.address" = safe_authority.map(|(host, _)| host),
            "server.port" = safe_authority.map(|(_, port)| otel_int(port)),
            "url.scheme" = request.uri().scheme_static_str(),
            "http.request.body.size" = request.body().size_hint().exact().map(otel_int),
            "http.request.method" = request.method().as_static_str(),
            "network.protocol.version" = request.version().as_static_str(),
            "http.response.status_code" = Empty,
            "http.response.body.size" = Empty,
            "hive.graphql.subgraph.name" = subgraph,
            "connector.source.name" = source,
            "connector.url.template" = template,
        );
        Self { span }
    }
}
