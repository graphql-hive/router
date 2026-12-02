use http::{header, HeaderMap};
use serde_json::{json, Map, Value};

use crate::{
    executor::response::graphql_error::{GraphQLError, GraphQLErrorPath},
    query_planner::connectors::{mapping::Variables, Connector, Source},
};

use super::{evaluate, ConnectorFailure};

pub(super) fn decode(headers: &HeaderMap, body: &[u8]) -> Result<Value, ConnectorFailure> {
    if body.is_empty() {
        return Ok(Value::Null);
    }
    let media = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok()?.parse::<mime::Mime>().ok());
    if media
        .as_ref()
        .is_none_or(|m| m.subtype() == mime::JSON || m.suffix() == Some(mime::JSON))
    {
        serde_json::from_slice(body).map_err(|_| ConnectorFailure::Response)
    } else if let Some(media) =
        media.filter(|m| m.type_() == mime::TEXT && m.subtype() == mime::PLAIN)
    {
        let encoding = media
            .get_param(mime::CHARSET)
            .and_then(|charset| encoding_rs::Encoding::for_label(charset.as_str().as_bytes()))
            .unwrap_or(encoding_rs::UTF_8);
        let (text, _, invalid) = encoding.decode(body);
        if invalid {
            return Err(ConnectorFailure::Response);
        }
        Ok(Value::String(text.into_owned()))
    } else {
        Ok(Value::Null)
    }
}

pub(super) fn failure(
    connector: &Connector,
    source: Option<&Source>,
    service: &str,
    occurrence: usize,
    key: &str,
    failure: ConnectorFailure,
    response: Option<(u16, &Value, &Variables)>,
) -> GraphQLError {
    let (message, code) = match failure {
        ConnectorFailure::Unsupported => (
            "Connector entity execution is not implemented",
            "CONNECTOR_EXECUTION_ERROR",
        ),
        ConnectorFailure::Request => ("Failed to build connector request", "CONNECTOR_FETCH"),
        ConnectorFailure::Response => (
            "The server returned data in an unexpected format.",
            "CONNECTOR_RESPONSE_INVALID",
        ),
        ConnectorFailure::Transport => ("HTTP client error", "HTTP_CLIENT_ERROR"),
        ConnectorFailure::Timeout => ("Gateway timeout", "GATEWAY_TIMEOUT"),
        ConnectorFailure::Limit => (
            "Connector response size limit exceeded",
            "CONNECTOR_RESPONSE_SIZE_LIMIT_EXCEEDED",
        ),
        ConnectorFailure::CircuitOpen => ("Circuit breaker open", "REQUEST_CIRCUIT_BREAKER_OPEN"),
        ConnectorFailure::Status => ("Request failed", "CONNECTOR_FETCH"),
    };
    let source_errors = source.and_then(|source| source.errors.as_ref());
    let connect_errors = connector.errors.as_ref();
    let coordinate = match connector.position.field_name.as_deref() {
        Some(field) => format!(
            "{service}:{}.{field}[{occurrence}]",
            connector.position.type_name
        ),
        None => format!("{service}:{}[{occurrence}]", connector.position.type_name),
    };
    let mut error = GraphQLError::from_message_and_code(message, code);
    let mut info = Map::from_iter([("connector".into(), json!({"coordinate": coordinate}))]);
    if let Some((status, data, vars)) = response {
        info.insert("http".into(), json!({"status": status}));
        if matches!(failure, ConnectorFailure::Status) {
            if let Some(selection) = connect_errors
                .and_then(|e| e.message.as_ref())
                .or_else(|| source_errors.and_then(|e| e.message.as_ref()))
            {
                let value = evaluate(selection, data, vars);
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
                    .and_then(|sel| evaluate(sel, data, vars))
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
    error.extensions.service_name = Some(service.to_owned());
    error.extensions.extensions = info
        .into_iter()
        .map(|(name, value)| (name, sonic_rs::to_value(&value).expect("JSON value")))
        .collect();
    let mut path = GraphQLErrorPath::with_capacity(1);
    path.push_field(key);
    error.path = Some(path);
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
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
        assert_eq!(decode(&headers, b"opaque").unwrap(), Value::Null);
    }
}
