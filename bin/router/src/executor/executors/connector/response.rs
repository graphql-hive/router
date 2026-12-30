use bytes::{Bytes, BytesMut};
use std::borrow::Cow;
use tokio::time::Instant;

use encoding_rs::{Encoding, UTF_8};
use http::{header, HeaderMap};
use mediatype::{names, MediaType, ReadParams};
use sonic_rs::Value;

use crate::{
    config::traffic_shaping::CompressionAlgorithm,
    executor::response::graphql_error::GraphQLError,
    http_utils::compression::{decompress_limited, LimitedDecodeError},
    query_planner::connectors::mapping::{
        to_document, At, Field, Json, ObjectBuilder, SelectionExt, Variables, View,
    },
};

use super::super::http::{is_identity_or_empty_encoding, next_chunk, until};
use super::{ConnectorExecutor, ConnectorFailure};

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
        return Ok(Value::new_null());
    }
    let media = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| MediaType::parse(value.to_str().ok()?).ok());
    match media {
        Some(media) if media.subty != names::JSON && media.suffix != Some(names::JSON) => {
            if media.ty != names::TEXT || media.subty != names::PLAIN {
                return Ok(Value::new_null());
            }
            let encoding = media
                .get_param(names::CHARSET)
                .and_then(|label| Encoding::for_label(label.unquoted_str().as_bytes()))
                .unwrap_or(UTF_8);
            let (text, _, invalid) = encoding.decode(body);
            if invalid {
                return Err(("invalid_text_encoding", None));
            }
            Ok(Value::copy_str(&text))
        }
        _ => sonic_rs::from_slice(body)
            .map_err(|err| ("invalid_json", Some([err.line(), err.column()]))),
    }
}

impl ConnectorExecutor {
    pub(super) fn failure(
        &self,
        failure: ConnectorFailure,
        response: Option<(u16, At<'_, '_>, &Variables<'_, '_>)>,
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
        let object = |name, value| Json::Object(vec![(Cow::Borrowed(name), value)]);
        let coordinate = object("coordinate", Json::String(self.coordinate.as_str().into()));
        let mut info = vec![(Cow::Borrowed("connector"), coordinate)];
        if let Some((status, data, vars)) = response {
            info.push((
                Cow::Borrowed("http"),
                object("status", Json::Number(status.into())),
            ));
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
                        .and_then(|value| value.at().as_str())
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
                    info = merge_fields(info, value.unwrap_or(Json::Null).into_fields());
                }
            }
        }
        info.retain(|(name, value)| match name.as_ref() {
            "code" => {
                error.extensions.code = Some(value.at().as_str().unwrap_or_default().to_owned());
                false
            }
            "service" | "affectedPath" => false,
            _ => true,
        });
        error.extensions.service_name = Some(self.subgraph.clone());
        error.extensions.extensions = info
            .into_iter()
            .map(|(name, value)| (name.into_owned(), to_document(&value)))
            .collect();
        error
    }
}

fn merge_fields<'v>(target: Vec<Field<'v>>, source: Vec<Field<'v>>) -> Vec<Field<'v>> {
    let mut merged = ObjectBuilder::from(target);
    for (key, value) in source {
        let Some((existing, value)) = merged.entry(key, value) else {
            continue;
        };
        *existing = match (existing.at().view(), value.at().view()) {
            (View::Object(_), View::Object(_)) => {
                let existing = std::mem::replace(existing, Json::Null);
                Json::Object(merge_fields(existing.into_fields(), value.into_fields()))
            }
            _ => value,
        };
    }
    merged.fields
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_planner::connectors::mapping::test_values::to_test_value;
    use http::HeaderValue;
    use serde_json::{json, Value};

    #[test]
    fn content_type_controls_decoding() {
        let decode = |headers: &HeaderMap, body: &[u8]| {
            super::decode(headers, body).map(|value| to_test_value(&value))
        };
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
