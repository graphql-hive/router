use bytes::{Bytes, BytesMut};
use tokio::time::Instant;

use encoding_rs::{Encoding, UTF_8};
use http::{header, HeaderMap};
use serde_json::{json, Map, Value};

use crate::{
    config::traffic_shaping::CompressionAlgorithm,
    executor::response::graphql_error::GraphQLError,
    http_utils::compression::{decompress_limited, LimitedDecodeError},
    query_planner::connectors::mapping::Variables,
};

use super::super::http::{is_identity_or_empty_encoding, next_chunk, until};
use super::{evaluate, ConnectorExecutor, ConnectorFailure};

enum ContentKind {
    Json,
    Text(&'static Encoding),
    Opaque,
}

pub(super) async fn read_http_body(
    headers: &HeaderMap,
    mut body: hyper::body::Incoming,
    limit: Option<usize>,
    deadline: Option<Instant>,
) -> Result<(Bytes, u64), ConnectorFailure> {
    let limit = limit.unwrap_or(usize::MAX);
    let bytes = until(deadline, async {
        let mut bytes = BytesMut::new();
        while let Some(chunk) = next_chunk(&mut body)
            .await
            .map_err(|_| ConnectorFailure::Response)?
        {
            if chunk.len() > limit - bytes.len() {
                return Err(ConnectorFailure::ResponseSizeLimit);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes.freeze())
    })
    .await
    .map_err(|_| ConnectorFailure::Timeout)??;
    if bytes.is_empty() {
        return Ok((bytes, 0));
    }
    let encoded_size = bytes.len() as u64;
    let Some(encoding) = headers
        .get(header::CONTENT_ENCODING)
        .filter(|value| !is_identity_or_empty_encoding(value))
    else {
        return Ok((bytes, encoded_size));
    };
    let algorithm = encoding
        .to_str()
        .ok()
        .and_then(CompressionAlgorithm::from_token)
        .ok_or(ConnectorFailure::Response)?;
    decompress_limited(&bytes, algorithm, limit, deadline)
        .map(|bytes| (Bytes::from(bytes), encoded_size))
        .map_err(|err| match err {
            LimitedDecodeError::Invalid => ConnectorFailure::Response,
            LimitedDecodeError::SizeLimit => ConnectorFailure::ResponseSizeLimit,
            LimitedDecodeError::Timeout => ConnectorFailure::Timeout,
        })
}

pub(super) fn decode(headers: &HeaderMap, body: &[u8]) -> Result<Value, String> {
    if body.is_empty()
        || headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse::<usize>().ok())
            == Some(0)
    {
        return Ok(Value::Null);
    }
    let media = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok()?.parse::<mime::Mime>().ok());
    let kind = match media {
        Some(media)
            if media.type_() == mime::TEXT
                && media.subtype() == mime::PLAIN
                && media.suffix() != Some(mime::JSON) =>
        {
            let encoding = media
                .get_param(mime::CHARSET)
                .and_then(|label| Encoding::for_label(label.as_str().as_bytes()));
            ContentKind::Text(encoding.unwrap_or(UTF_8))
        }
        Some(media) if media.subtype() != mime::JSON && media.suffix() != Some(mime::JSON) => {
            ContentKind::Opaque
        }
        _ => ContentKind::Json,
    };
    match kind {
        ContentKind::Opaque => Ok(Value::Null),
        ContentKind::Text(encoding) => {
            let (text, _, invalid) = encoding.decode(body);
            if invalid {
                return Err(format!("invalid {} text response", encoding.name()));
            }
            Ok(Value::String(text.into_owned()))
        }
        ContentKind::Json => serde_json::from_slice(body).map_err(|err| err.to_string()),
    }
}

pub(super) fn failure(
    executor: &ConnectorExecutor,
    failure: ConnectorFailure,
    response: Option<(u16, &Value, &Variables<'_>)>,
    count: &mut usize,
) -> GraphQLError {
    let (message, code) = match failure {
        ConnectorFailure::Request => ("Failed to build connector request", "CONNECTOR_FETCH"),
        ConnectorFailure::Response => (
            "The server returned data in an unexpected format.",
            "CONNECTOR_RESPONSE_INVALID",
        ),
        ConnectorFailure::Transport => ("HTTP client error", "HTTP_CLIENT_ERROR"),
        ConnectorFailure::Timeout => ("Gateway timeout", "GATEWAY_TIMEOUT"),
        ConnectorFailure::CircuitOpen => ("Circuit breaker open", "REQUEST_CIRCUIT_BREAKER_OPEN"),
        ConnectorFailure::RequestLimit => {
            ("Connector request limit exceeded", "REQUEST_LIMIT_EXCEEDED")
        }
        ConnectorFailure::ResponseSizeLimit => (
            "Connector response size limit exceeded",
            "CONNECTOR_RESPONSE_SIZE_LIMIT_EXCEEDED",
        ),
        ConnectorFailure::Status => ("Request failed", "CONNECTOR_FETCH"),
    };
    let source_errors = executor
        .source
        .as_ref()
        .and_then(|source| source.errors.as_ref());
    let connect_errors = executor.connector.errors.as_ref();
    let mut error = GraphQLError::from_message_and_code(message, code);
    let mut info = Map::from_iter([(
        "connector".into(),
        json!({"coordinate": executor.coordinate}),
    )]);
    if let Some((status, data, vars)) = response {
        info.insert("http".into(), json!({"status": status}));
        if matches!(failure, ConnectorFailure::Status) {
            if let Some(selection) = connect_errors
                .and_then(|e| e.message.as_ref())
                .or_else(|| source_errors.and_then(|e| e.message.as_ref()))
            {
                let value = evaluate(selection, data, vars, count);
                error.message = value
                    .as_ref()
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
            }
            for settings in source_errors.into_iter().chain(connect_errors) {
                if let Some(Value::Object(extensions)) = settings
                    .extensions
                    .as_ref()
                    .and_then(|sel| evaluate(sel, data, vars, count))
                {
                    merge_object(&mut info, extensions);
                }
            }
        }
    }
    if let Some(code) = info.shift_remove("code") {
        error.extensions.code = Some(code.as_str().unwrap_or_default().to_owned());
    }
    info.shift_remove("service");
    info.shift_remove("affectedPath");
    error.extensions.service_name = Some(executor.service.clone());
    error.extensions.extensions = info
        .into_iter()
        .map(|(name, value)| (name, sonic_rs::to_value(&value).expect("JSON value")))
        .collect();
    error
}

fn merge_object(target: &mut Map<String, Value>, source: Map<String, Value>) {
    for (key, value) in source {
        match (target.get_mut(&key), value) {
            (Some(Value::Object(inner)), Value::Object(incoming)) => merge_object(inner, incoming),
            (Some(existing), value) => *existing = value,
            (None, value) => {
                target.insert(key, value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    #[test]
    fn content_type_controls_decoding() {
        let mut headers = HeaderMap::new();
        assert_eq!(decode(&headers, b"").unwrap(), Value::Null);
        assert_eq!(decode(&headers, b"[1,2]").unwrap(), json!([1, 2]));
        assert!(decode(&headers, b"not json").is_err());
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/item+json"),
        );
        assert_eq!(
            decode(&headers, br#"{"ok":true}"#).unwrap(),
            json!({"ok":true})
        );
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=iso-8859-1"),
        );
        assert_eq!(decode(&headers, b"\xa3").unwrap(), json!("£"));
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=unrecognized"),
        );
        assert_eq!(decode(&headers, "café".as_bytes()).unwrap(), json!("café"));
        assert!(decode(&headers, b"\xff").is_err());
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("not a type"));
        assert_eq!(decode(&headers, b"true").unwrap(), json!(true));
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
        assert_eq!(decode(&headers, b"opaque").unwrap(), Value::Null);
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-amz-json-1.0"),
        );
        assert_eq!(decode(&headers, br#"{"ok":true}"#).unwrap(), Value::Null);
    }

    #[test]
    fn raw_selection_maps_plain_text_and_empty_responses() {
        use crate::query_planner::connectors::{mapping::Selection, ConnectVersion};

        let selection = Selection::parse("$", ConnectVersion::V0_3).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        let map = |headers: &HeaderMap, body: &[u8]| {
            selection
                .apply(&decode(headers, body).unwrap(), &Variables::new())
                .0
        };
        assert_eq!(map(&headers, b"plain text"), Some(json!("plain text")));
        assert_eq!(map(&headers, b""), Some(Value::Null));
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
        assert_eq!(map(&headers, b"ignored"), Some(Value::Null));
    }
}
