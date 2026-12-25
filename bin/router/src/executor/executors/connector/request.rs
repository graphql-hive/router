use bytes::Bytes;
use http::{header, HeaderMap, HeaderValue, Method, Request, Uri};
use mediatype::{names, MediaType};
use percent_encoding::utf8_percent_encode;

use crate::query_planner::connectors::{
    mapping::{
        has_dot_segments, scalar_string, validate_http_origin, At, Items, Json, Selection,
        SelectionExt, TemplateExt, TemplateMode, Variables, View, URL_COMPONENT,
    },
    ConnectHttp, Header, HeaderValue as ConnectorHeader, SourceHttp,
};

const FORM: MediaType<'static> = MediaType::new(names::APPLICATION, names::x_::WWW_FORM_URLENCODED);

#[allow(clippy::too_many_arguments)]
pub(super) fn build(
    source: Option<&SourceHttp>,
    override_url: Option<&Uri>,
    connect: &ConnectHttp,
    effective_headers: &[Header],
    incoming: &HeaderMap,
    vars: &Variables<'_, '_>,
    count: &mut usize,
    configure_headers: impl FnOnce(&mut HeaderMap) -> Result<(), &'static str>,
) -> Result<Request<Bytes>, String> {
    let uri = uri(source, override_url, connect, vars, count)?;
    let mut headers = HeaderMap::new();
    for part in effective_headers {
        let name = &part.name;
        match &part.value {
            ConnectorHeader::From(from) => {
                for value in incoming.get_all(from) {
                    headers.append(name, value.clone());
                }
            }
            ConnectorHeader::Value(value) => {
                let text = value
                    .render(vars, TemplateMode::Header, count)
                    .map_err(|err| format!("rendering connector header {name}: {err}"))?;
                let value = HeaderValue::try_from(text)
                    .map_err(|err| format!("invalid connector header {name}: {err}"))?;
                headers.insert(name, value);
            }
        }
    }
    configure_headers(&mut headers)?;
    let body = if let Some(selection) = &connect.body {
        let content_type = headers
            .entry(header::CONTENT_TYPE)
            .or_insert(HeaderValue::from_static("application/json"));
        let is_form = content_type
            .to_str()
            .ok()
            .and_then(|value| MediaType::parse(value).ok())
            .is_some_and(|media| media.essence() == FORM);
        match selection.apply(Json::Object(Vec::new()).at(), vars, count)? {
            Some(value) if is_form => form(value.at())?.into_bytes(),
            Some(value) => sonic_rs::to_vec(&value)
                .map_err(|err| format!("encoding JSON request body: {err}"))?,
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let method = Method::from(connect.method);
    // hyper frames nonempty bodies on other methods from the exact size of Full<Bytes>.
    if matches!(method, Method::POST | Method::PUT | Method::PATCH) {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(body.len()));
    }
    if let Some(value) = super::DEFAULT_ACCEPT_ENCODING.as_ref() {
        headers
            .entry(header::ACCEPT_ENCODING)
            .or_insert_with(|| value.clone());
    }
    let mut request = Request::new(Bytes::from(body));
    *request.uri_mut() = uri;
    *request.method_mut() = method;
    *request.headers_mut() = headers;
    Ok(request)
}

fn uri(
    source: Option<&SourceHttp>,
    override_url: Option<&Uri>,
    connect: &ConnectHttp,
    vars: &Variables<'_, '_>,
    count: &mut usize,
) -> Result<Uri, String> {
    let connect_url = connect
        .url
        .render(vars, TemplateMode::Url, count)
        .map_err(|err| format!("rendering connect URL: {err}"))?;
    let connect_url = connect_url.split('#').next().unwrap_or_default();
    let base = if let Some(override_url) = override_url {
        override_url.clone()
    } else if let Some(source) = source {
        let base = source
            .base_url
            .render(vars, TemplateMode::SourceUrl, count)
            .map_err(|err| format!("rendering source base URL: {err}"))?;
        let uri = base
            .split('#')
            .next()
            .unwrap_or_default()
            .parse::<Uri>()
            .map_err(|err| format!("invalid rendered source base URL: {err}"))?;
        if !source.base_url.has_static_url_origin() {
            validate_http_origin(&uri)?;
        }
        uri
    } else {
        connect_url
            .parse::<Uri>()
            .map_err(|err| format!("invalid rendered connect URL: {err}"))?
    };
    let mut path = base.path().to_owned();
    let mut query = base.query().unwrap_or_default().to_owned();
    if let Some(source) = source {
        let (connect_path, connect_query) =
            connect_url.split_once('?').unwrap_or((connect_url, ""));
        path_segments(&mut path, source.path.as_ref(), vars, count)?;
        if !matches!(connect_path, "" | "/") {
            if path.ends_with('/') {
                path.push_str(connect_path.trim_start_matches('/'));
            } else {
                if !connect_path.starts_with('/') {
                    path.push('/');
                }
                path.push_str(connect_path);
            }
        }
        query_params(&mut query, source.query_params.as_ref(), vars, count)?;
        if !connect_query.is_empty() {
            query_separator(&mut query);
            query.push_str(connect_query);
        }
    }
    path_segments(&mut path, connect.path.as_ref(), vars, count)?;
    query_params(&mut query, connect.query_params.as_ref(), vars, count)?;
    if (connect.url.has_expressions()
        || connect.path.is_some()
        || source.is_some_and(|s| {
            (override_url.is_none() && s.base_url.has_expressions()) || s.path.is_some()
        }))
        && has_dot_segments(&path)
    {
        return Err("URL path cannot contain dot segments".into());
    }
    if !query.is_empty() {
        path.push('?');
        path.push_str(&query);
    }
    let mut parts = base.into_parts();
    parts.path_and_query = Some(
        path.parse()
            .map_err(|err| format!("invalid assembled URL path or query: {err}"))?,
    );
    Uri::from_parts(parts).map_err(|err| format!("invalid assembled URL: {err}"))
}

fn path_segments(
    path: &mut String,
    sel: Option<&Selection>,
    vars: &Variables<'_, '_>,
    count: &mut usize,
) -> Result<(), &'static str> {
    let empty = Json::Object(Vec::new());
    if let Some(value) = sel.map_or(Ok(None), |sel| sel.apply(empty.at(), vars, count))? {
        let segments = value.at().as_items();
        for segment in segments.ok_or("http.path must return an array")?.iter() {
            if !path.ends_with('/') {
                path.push('/');
            }
            let text = scalar_string(segment)?;
            path.extend(utf8_percent_encode(&text, URL_COMPONENT));
        }
    }
    Ok(())
}

fn query_separator(query: &mut String) {
    if !query.is_empty() && !query.ends_with('&') {
        query.push('&');
    }
}

fn query_params(
    query: &mut String,
    sel: Option<&Selection>,
    vars: &Variables<'_, '_>,
    count: &mut usize,
) -> Result<(), &'static str> {
    let empty = Json::Object(Vec::new());
    if let Some(value) = sel.map_or(Ok(None), |sel| sel.apply(empty.at(), vars, count))? {
        let params = value.at().as_fields();
        for (key, value) in params
            .ok_or("http.queryParams must return an object")?
            .iter()
        {
            if value.is_null() {
                continue;
            }
            let items = value.as_items();
            let single = items.is_none().then_some(value);
            for value in items.into_iter().flat_map(Items::iter).chain(single) {
                query_separator(query);
                query.extend(utf8_percent_encode(key, URL_COMPONENT));
                query.push('=');
                let text = scalar_string(value)?;
                query.extend(utf8_percent_encode(&text, URL_COMPONENT));
            }
        }
    }
    Ok(())
}

fn form(value: At<'_, '_>) -> Result<String, &'static str> {
    fn append(
        writer: &mut url::form_urlencoded::Serializer<'_, String>,
        key: &str,
        value: At<'_, '_>,
    ) {
        match value.view() {
            View::Object(object) => {
                for (child, value) in object.iter() {
                    if key.is_empty() {
                        append(writer, child, value);
                    } else {
                        append(writer, &format!("{key}[{child}]"), value);
                    }
                }
            }
            View::Array(items) => {
                for (index, value) in items.iter().enumerate() {
                    append(writer, &format!("{key}[{index}]"), value);
                }
            }
            _ => {
                writer.append_pair(key, &scalar_string(value).expect("form value is scalar"));
            }
        }
    }
    let mut writer = url::form_urlencoded::Serializer::new(String::new());
    let fields = value.as_fields().ok_or("form body must be an object")?;
    for (key, value) in fields.iter() {
        append(&mut writer, key, value);
    }
    Ok(writer.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_planner::connectors::{
        mapping::{test_values::variables, StringTemplate},
        ConnectVersion, ConnectorHttpMethod,
    };
    use http::HeaderName;
    use serde_json::json;

    #[test]
    fn url_values_cannot_change_path_or_query_boundaries() {
        let connect = ConnectHttp {
            method: ConnectorHttpMethod::Get,
            url: StringTemplate::parse(
                "http://example.test/lookup/{$args.id}?raw={$args.id}",
                ConnectVersion::V0_4,
            )
            .unwrap(),
            path: Some(Selection::parse("[$args.id]", ConnectVersion::V0_4).unwrap()),
            query_params: Some(
                Selection::parse(
                    "repeat: [$args.id, null, $args.id] omit: null",
                    ConnectVersion::V0_4,
                )
                .unwrap(),
            ),
            body: None,
            headers: Vec::new(),
        };
        let vars = |id| variables([("args", json!({"id": id}))]);
        let uri = uri(None, None, &connect, &vars("x/y?a=b&c=d#e"), &mut 0).unwrap();
        assert_eq!(
            uri.path(),
            "/lookup/x%2Fy%3Fa%3Db%26c%3Dd%23e/x%2Fy%3Fa%3Db%26c%3Dd%23e"
        );
        assert_eq!(uri.query(), Some("raw=x%2Fy%3Fa%3Db%26c%3Dd%23e&repeat=x%2Fy%3Fa%3Db%26c%3Dd%23e&repeat=&repeat=x%2Fy%3Fa%3Db%26c%3Dd%23e"));
        assert!(super::uri(None, None, &connect, &vars(".."), &mut 0).is_err());
    }

    #[test]
    fn overriding_headers_are_selected_before_evaluating_templates() {
        use crate::query_planner::connectors::{Connector, ConnectorPosition};
        let version = ConnectVersion::V0_4;
        let source = SourceHttp {
            base_url: StringTemplate::parse("https://example.test", version).unwrap(),
            path: None,
            query_params: None,
            headers: vec![Header {
                name: HeaderName::from_static("x-track"),
                value: ConnectorHeader::Value(StringTemplate::parse("{$args}", version).unwrap()),
            }],
        };
        let connect = ConnectHttp {
            method: ConnectorHttpMethod::Get,
            url: StringTemplate::parse("/lookup", version).unwrap(),
            path: None,
            query_params: None,
            body: None,
            headers: vec![Header {
                name: HeaderName::from_static("x-track"),
                value: ConnectorHeader::From(HeaderName::from_static("x-client-track")),
            }],
        };
        let connector = Connector {
            id: None,
            position: ConnectorPosition {
                type_name: "Query".into(),
                field_name: Some("item".into()),
            },
            source: Some("api".into()),
            selection: Selection::parse("$", version).unwrap(),
            entity: false,
            http: Some(connect),
            batch: None,
            errors: None,
            is_success: None,
        };
        let headers: Vec<_> = connector
            .effective_headers(Some(&source))
            .cloned()
            .collect();
        let connect = connector.http.as_ref().unwrap();
        let mut incoming = HeaderMap::new();
        let vars = variables([("args", json!({}))]);
        assert!(!build(
            Some(&source),
            None,
            connect,
            &headers,
            &incoming,
            &vars,
            &mut 0,
            |_| Ok(())
        )
        .unwrap()
        .headers()
        .contains_key("x-track"));
        incoming.append("x-client-track", HeaderValue::from_static("one"));
        incoming.append("x-client-track", HeaderValue::from_static("two"));
        let request = build(
            Some(&source),
            None,
            connect,
            &headers,
            &incoming,
            &vars,
            &mut 0,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(
            request
                .headers()
                .get_all("x-track")
                .iter()
                .collect::<Vec<_>>(),
            ["one", "two"]
        );
    }

    #[test]
    fn joins_slashes_and_discards_fragments() {
        let parse = |url| StringTemplate::parse(url, ConnectVersion::V0_4).unwrap();
        for base in [
            "https://example.test/items?first=1#base",
            "https://example.test/items/?first=1#base",
        ] {
            let source = SourceHttp {
                base_url: parse(base),
                path: None,
                query_params: None,
                headers: Vec::new(),
            };
            for path in ["entry?second=2#ignored", "/entry?second=2#ignored"] {
                let connect = ConnectHttp {
                    method: ConnectorHttpMethod::Get,
                    url: parse(path),
                    path: None,
                    query_params: None,
                    body: None,
                    headers: Vec::new(),
                };
                let uri = uri(Some(&source), None, &connect, &variables([]), &mut 0).unwrap();
                assert_eq!(
                    uri.to_string(),
                    "https://example.test/items/entry?first=1&second=2"
                );
            }
        }
    }

    #[test]
    fn joins_leading_source_url_expression() {
        use crate::query_planner::connectors::mapping::UrlKind;
        let parse = |url| StringTemplate::parse(url, ConnectVersion::V0_4).unwrap();
        let mut source = SourceHttp {
            base_url: parse("{$env.BASE_URL}"),
            path: None,
            query_params: None,
            headers: Vec::new(),
        };
        source.base_url.validate_url(UrlKind::Source).unwrap();
        let connect = ConnectHttp {
            method: ConnectorHttpMethod::Get,
            url: parse("/items/{$args.id}?id={$args.id}"),
            path: None,
            query_params: None,
            body: None,
            headers: Vec::new(),
        };
        let vars = |base| {
            variables([
                ("env", json!({"BASE_URL": base})),
                ("config", json!({"BASE_URL": base, "segment": "x/y&z"})),
                ("args", json!({"id": "x/y&z"})),
            ])
        };
        for (base, prefix, query) in [
            ("https://api.test", "", ""),
            ("https://api.test/", "", ""),
            ("https://api.test/v1", "/v1", ""),
            ("https://api.test/v1/", "/v1", ""),
            ("https://api.test/v1?scope=base", "/v1", "scope=base&"),
        ] {
            let uri = uri(Some(&source), None, &connect, &vars(base), &mut 0).unwrap();
            assert_eq!(
                uri.to_string(),
                format!("https://api.test{prefix}/items/x%2Fy%26z?{query}id=x%2Fy%26z")
            );
        }
        for (base, error) in [
            ("ftp://api.test", "URL requires an HTTP(S) scheme and host"),
            ("/v1", "URL requires an HTTP(S) scheme and host"),
            (
                "https://api.test/v1/%2e%2e",
                "URL path cannot contain dot segments",
            ),
        ] {
            assert_eq!(
                uri(Some(&source), None, &connect, &vars(base), &mut 0).unwrap_err(),
                error
            );
        }

        source.base_url = parse("{$config.BASE_URL}/{$config.segment}");
        source.base_url.validate_url(UrlKind::Source).unwrap();
        let uri = uri(
            Some(&source),
            None,
            &connect,
            &vars("http://api.test"),
            &mut 0,
        )
        .unwrap();
        assert_eq!(
            uri.to_string(),
            "http://api.test/x%2Fy%26z/items/x%2Fy%26z?id=x%2Fy%26z"
        );
    }

    #[test]
    fn unset_source_origin_fails_at_request_time() {
        use crate::query_planner::connectors::mapping::UrlKind;
        let parse = |url| StringTemplate::parse(url, ConnectVersion::V0_4).unwrap();
        let connect = ConnectHttp {
            method: ConnectorHttpMethod::Get,
            url: parse("/entry"),
            path: None,
            query_params: None,
            body: None,
            headers: Vec::new(),
        };
        let vars = variables([("env", json!({})), ("config", json!({}))]);
        for template in [
            "{$env.BASE_URL}",
            "https://{$env.host}:{$config.port}/items",
        ] {
            let base_url = parse(template);
            base_url.validate_url(UrlKind::Source).unwrap();
            let source = SourceHttp {
                base_url,
                path: None,
                query_params: None,
                headers: Vec::new(),
            };
            assert!(uri(Some(&source), None, &connect, &vars, &mut 0).is_err());
            let override_url = Uri::from_static("https://override.test/fallback?scope=override");
            let uri = uri(Some(&source), Some(&override_url), &connect, &vars, &mut 0).unwrap();
            assert_eq!(
                uri.to_string(),
                "https://override.test/fallback/entry?scope=override"
            );
        }
    }

    #[test]
    fn request_methods_missing_body_mapping_and_invalid_header_values() {
        let version = ConnectVersion::V0_4;
        let mut connect = ConnectHttp {
            method: ConnectorHttpMethod::Put,
            url: StringTemplate::parse("https://example.test", version).unwrap(),
            path: None,
            query_params: None,
            body: Some(Selection::parse("$args.missing", version).unwrap()),
            headers: vec![Header {
                name: HeaderName::from_static("x-label"),
                value: ConnectorHeader::Value(
                    StringTemplate::parse("{$args.label}", version).unwrap(),
                ),
            }],
        };
        for (method, wire) in [
            (ConnectorHttpMethod::Get, Method::GET),
            (ConnectorHttpMethod::Post, Method::POST),
            (ConnectorHttpMethod::Put, Method::PUT),
            (ConnectorHttpMethod::Patch, Method::PATCH),
            (ConnectorHttpMethod::Delete, Method::DELETE),
        ] {
            connect.method = method;
            let vars = variables([("args", json!({"label": "valid"}))]);
            let request = build(
                None,
                None,
                &connect,
                &connect.headers,
                &HeaderMap::new(),
                &vars,
                &mut 0,
                |_| Ok(()),
            )
            .unwrap();
            assert_eq!(request.method(), wire);
            assert_eq!(request.headers()[header::CONTENT_TYPE], "application/json");
            assert_eq!(
                request.headers().get(header::CONTENT_LENGTH),
                (!matches!(wire, Method::GET | Method::DELETE))
                    .then_some(&HeaderValue::from_static("0"))
            );
        }
        let vars = variables([("args", json!({"label": "ok\r\nx-injected: yes"}))]);
        let error = build(
            None,
            None,
            &connect,
            &connect.headers,
            &HeaderMap::new(),
            &vars,
            &mut 0,
            |_| Ok(()),
        )
        .unwrap_err();
        let details = format!("{error:?}");
        assert!(details.contains("x-label"), "{details}");
        assert!(!details.contains("x-injected"), "{details}");
    }

    #[test]
    fn null_query_params_body_and_header_match_connector_transport() {
        let version = ConnectVersion::V0_3;
        let mut connect = ConnectHttp {
            method: ConnectorHttpMethod::Post,
            url: StringTemplate::parse("https://example.test/alerts?fixed=1", version).unwrap(),
            path: None,
            query_params: Some(Selection::parse("$args.input { status }", version).unwrap()),
            body: Some(Selection::parse("$args.input", version).unwrap()),
            headers: vec![Header {
                name: HeaderName::from_static("x-label"),
                value: ConnectorHeader::Value(
                    StringTemplate::parse("{$args.input}", version).unwrap(),
                ),
            }],
        };
        let vars = variables([("args", json!({"input": null}))]);
        assert_eq!(
            uri(None, None, &connect, &vars, &mut 0).unwrap_err(),
            "http.queryParams must return an object"
        );

        connect.query_params = None;
        for (method, length) in [
            (ConnectorHttpMethod::Get, None),
            (ConnectorHttpMethod::Delete, None),
            (ConnectorHttpMethod::Post, Some("4")),
            (ConnectorHttpMethod::Put, Some("4")),
            (ConnectorHttpMethod::Patch, Some("4")),
        ] {
            connect.method = method;
            let request = build(
                None,
                None,
                &connect,
                &connect.headers,
                &HeaderMap::new(),
                &vars,
                &mut 0,
                |_| Ok(()),
            )
            .unwrap();
            assert_eq!(request.headers()["x-label"], "");
            assert_eq!(request.headers()[header::CONTENT_TYPE], "application/json");
            assert_eq!(
                request.headers().get(header::CONTENT_LENGTH),
                length.map(HeaderValue::from_static).as_ref()
            );
            assert_eq!(request.into_body(), "null");
        }
        assert!(form(At::Built(&Json::Null)).is_err());
    }

    #[test]
    fn request_body_encoding_matches_content_type() {
        let version = ConnectVersion::V0_4;
        let connect = ConnectHttp {
            method: ConnectorHttpMethod::Post,
            url: StringTemplate::parse("https://example.test/submit", version).unwrap(),
            path: None,
            query_params: None,
            body: Some(Selection::parse("$args.input", version).unwrap()),
            headers: Vec::new(),
        };
        let vars = variables([(
            "args",
            json!({"input": {"data": [{"name": "blue sky"}, null]}}),
        )]);
        let form = "data%5B0%5D%5Bname%5D=blue+sky&data%5B1%5D=";
        let json = r#"{"data":[{"name":"blue sky"},null]}"#;
        for (content_type, expected) in [
            ("application/x-www-form-urlencoded", form),
            ("Application/X-WWW-Form-Urlencoded", form),
            ("application/x-www-form-urlencoded; charset=UTF-8", form),
            ("application/x-www-form-urlencoded+json", json),
            ("application/json", json),
        ] {
            let request = build(
                None,
                None,
                &connect,
                &[],
                &HeaderMap::new(),
                &vars,
                &mut 0,
                |headers| {
                    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(request.headers()[header::CONTENT_TYPE], content_type);
            assert_eq!(request.into_body(), expected, "{content_type}");
        }
    }
}
