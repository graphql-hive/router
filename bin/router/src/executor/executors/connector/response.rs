use bytes::{Bytes, BytesMut};
use std::collections::HashSet;
use tokio::time::Instant;

use encoding_rs::{Encoding, UTF_8};
use http::{header, HeaderMap};
use mediatype::{names, MediaType, ReadParams};
use serde_json::{json, Map, Value};

use crate::{
    config::traffic_shaping::CompressionAlgorithm,
    executor::response::{graphql_error::GraphQLError, value::Value as ResponseValue},
    http_utils::compression::{decompress_limited, LimitedDecodeError},
    query_planner::connectors::mapping::Variables,
    query_planner::planner::plan_nodes::CustomScalarPaths,
};

use super::super::http::{is_identity_or_empty_encoding, next_chunk, until};
use super::{ConnectorExecutor, ConnectorFailure};

pub(super) fn into_data<'a>(
    value: Value,
    paths: Option<&CustomScalarPaths>,
    keys: &'a boxcar::Vec<String>,
    names: &mut HashSet<&'a str>,
) -> ResponseValue<'a> {
    if paths.is_some_and(|paths| paths.terminal) {
        return ResponseValue::RawJson(value.to_string().into());
    }
    match value {
        Value::Null => ResponseValue::Null,
        Value::Bool(b) => ResponseValue::Bool(b),
        Value::Number(n) => {
            if let Some(n) = n.as_u64() {
                ResponseValue::U64(n)
            } else if let Some(n) = n.as_i64() {
                ResponseValue::I64(n)
            } else {
                ResponseValue::F64(n.as_f64().expect("json number"))
            }
        }
        Value::String(s) => ResponseValue::String(s.into()),
        Value::Array(items) => ResponseValue::Array(
            items
                .into_iter()
                .map(|item| into_data(item, paths, keys, names))
                .collect(),
        ),
        Value::Object(fields) => ResponseValue::Object(
            fields
                .into_iter()
                .map(|(name, value)| {
                    let key = if let Some(key) = names.get(name.as_str()) {
                        *key
                    } else {
                        let key = keys[keys.push(name)].as_str();
                        names.insert(key);
                        key
                    };
                    (
                        key,
                        into_data(value, paths.and_then(|p| p.child(key)), keys, names),
                    )
                })
                .collect(),
        ),
    }
}

pub(super) async fn read_http_body(
    headers: &HeaderMap,
    mut body: hyper::body::Incoming,
    limit: Option<usize>,
    deadline: Option<Instant>,
) -> Result<(Bytes, u64), (ConnectorFailure, &'static str)> {
    let limit = limit.unwrap_or(usize::MAX);
    let bytes = until(deadline, async {
        let mut bytes = BytesMut::new();
        while let Some(chunk) = next_chunk(&mut body)
            .await
            .map_err(|_| (ConnectorFailure::Response, "body_read"))?
        {
            if chunk.len() > limit - bytes.len() {
                return Err((ConnectorFailure::ResponseSizeLimit, "body_size_limit"));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes.freeze())
    })
    .await
    .map_err(|_| (ConnectorFailure::Timeout, "response_body_timeout"))??;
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
        .ok_or((ConnectorFailure::Response, "unsupported_encoding"))?;
    decompress_limited(&bytes, algorithm, limit, deadline)
        .map(|bytes| (Bytes::from(bytes), encoded_size))
        .map_err(|err| match err {
            LimitedDecodeError::Invalid => (ConnectorFailure::Response, "decompression"),
            LimitedDecodeError::SizeLimit => (
                ConnectorFailure::ResponseSizeLimit,
                "decompressed_size_limit",
            ),
            LimitedDecodeError::Timeout => (ConnectorFailure::Timeout, "response_body_timeout"),
        })
}

/// Decodes a connector response body. A failure is a fixed reason plus the line and column of a
/// JSON syntax error, never the parser message, which can quote the body.
pub(super) fn decode(
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Value, (&'static str, Option<[usize; 2]>)> {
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
        .and_then(|value| MediaType::parse(value.to_str().ok()?).ok());
    match media {
        Some(media) if media.subty != names::JSON && media.suffix != Some(names::JSON) => {
            if media.ty != names::TEXT || media.subty != names::PLAIN {
                return Ok(Value::Null);
            }
            let encoding = media
                .get_param(names::CHARSET)
                .and_then(|label| Encoding::for_label(label.unquoted_str().as_bytes()))
                .unwrap_or(UTF_8);
            let (text, _, invalid) = encoding.decode(body);
            if invalid {
                return Err(("invalid_text_encoding", None));
            }
            Ok(Value::String(text.into_owned()))
        }
        _ => serde_json::from_slice(body)
            .map_err(|err| ("invalid_json", Some([err.line(), err.column()]))),
    }
}

impl ConnectorExecutor {
    pub(super) fn failure(
        &self,
        failure: ConnectorFailure,
        response: Option<(u16, &Value, &Variables<'_>)>,
        count: &mut usize,
    ) -> GraphQLError {
        let (message, code) = match failure {
            ConnectorFailure::Request => ("Failed to build connector request", "CONNECTOR_FETCH"),
            ConnectorFailure::Signing => ("Failed to sign connector request", "CONNECTOR_FETCH"),
            ConnectorFailure::Response => (
                "The server returned data in an unexpected format.",
                "CONNECTOR_RESPONSE_INVALID",
            ),
            ConnectorFailure::Transport => ("HTTP client error", "HTTP_CLIENT_ERROR"),
            ConnectorFailure::Timeout | ConnectorFailure::SlotTimeout => {
                ("Gateway timeout", "GATEWAY_TIMEOUT")
            }
            ConnectorFailure::CircuitOpen => {
                ("Circuit breaker open", "REQUEST_CIRCUIT_BREAKER_OPEN")
            }
            ConnectorFailure::RequestLimit => {
                ("Connector request limit exceeded", "REQUEST_LIMIT_EXCEEDED")
            }
            ConnectorFailure::ResponseSizeLimit => (
                "Connector response size limit exceeded",
                "CONNECTOR_RESPONSE_SIZE_LIMIT_EXCEEDED",
            ),
            ConnectorFailure::Status => ("Request failed", "CONNECTOR_FETCH"),
        };
        let source_errors = self
            .source
            .as_ref()
            .and_then(|source| source.errors.as_ref());
        let connect_errors = self.connector.errors.as_ref();
        let mut error = GraphQLError::from_message_and_code(message, code);
        let mut info =
            Map::from_iter([("connector".into(), json!({"coordinate": self.coordinate}))]);
        if let Some((status, data, vars)) = response {
            info.insert("http".into(), json!({"status": status}));
            if matches!(failure, ConnectorFailure::Status) {
                if let Some(selection) = connect_errors
                    .and_then(|e| e.message.as_ref())
                    .or_else(|| source_errors.and_then(|e| e.message.as_ref()))
                {
                    let Ok(value) = selection.apply(data, vars, count) else {
                        return self.failure(ConnectorFailure::Response, response, count);
                    };
                    error.message = value
                        .as_ref()
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                }
                for settings in source_errors.into_iter().chain(connect_errors) {
                    let Some(selection) = &settings.extensions else {
                        continue;
                    };
                    let Ok(value) = selection.apply(data, vars, count) else {
                        return self.failure(ConnectorFailure::Response, response, count);
                    };
                    if let Some(Value::Object(extensions)) = value {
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
        error.extensions.service_name = Some(self.subgraph.clone());
        error.extensions.extensions = info
            .into_iter()
            .map(|(name, value)| (name, sonic_rs::to_value(&value).expect("JSON value")))
            .collect();
        error
    }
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
    fn keeps_custom_scalars_raw_and_reuses_keys() {
        let keys = boxcar::Vec::new();
        let mut paths = CustomScalarPaths::default();
        paths.insert_path(["rows", "payload"]);
        let data = json!({"rows": [
            {"id": u64::MAX, "payload": {"a\tb": 1}},
            {"id": -1, "payload": [true, null, 2.5]}
        ]});
        let result = into_data(data.clone(), Some(&paths), &keys, &mut HashSet::new());
        assert_eq!(keys.count(), 3);
        assert_eq!(
            serde_json::from_str::<Value>(&sonic_rs::to_string(&result).unwrap()).unwrap(),
            data
        );
    }

    #[test]
    fn content_type_controls_decoding() {
        let mut headers = HeaderMap::new();
        assert_eq!(decode(&headers, b"").unwrap(), Value::Null);
        assert_eq!(decode(&headers, b"[1,2]").unwrap(), json!([1, 2]));
        assert_eq!(
            decode(&headers, br#"{"secret":tru}"#).unwrap_err(),
            ("invalid_json", Some([1, 14]))
        );
        for content_type in [
            "APPLICATION/JSON",
            "Application/Item+JSON; charset=UTF-8",
            "Text/Plain+JSON",
        ] {
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
            assert_eq!(
                decode(&headers, br#"{"ok":true}"#).unwrap(),
                json!({"ok":true})
            );
        }
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(r#"Text/PLAIN; Charset="ISO-8859-1""#),
        );
        assert_eq!(decode(&headers, b"\xa3").unwrap(), json!("£"));
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=unrecognized"),
        );
        assert_eq!(decode(&headers, "café".as_bytes()).unwrap(), json!("café"));
        assert_eq!(
            decode(&headers, b"\xff").unwrap_err(),
            ("invalid_text_encoding", None)
        );
        for content_type in ["not a type", "text/plain; charset"] {
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
            assert_eq!(decode(&headers, b"true").unwrap(), json!(true));
        }
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
        assert_eq!(decode(&headers, b"opaque").unwrap(), Value::Null);
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-amz-json-1.0"),
        );
        assert_eq!(decode(&headers, br#"{"ok":true}"#).unwrap(), Value::Null);
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        assert_eq!(
            decode(&headers, b"plain text").unwrap(),
            json!("plain text")
        );
        assert_eq!(decode(&headers, b"").unwrap(), Value::Null);
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
        assert_eq!(decode(&headers, b"ignored").unwrap(), Value::Null);
    }
}
