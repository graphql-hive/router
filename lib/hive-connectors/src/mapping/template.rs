use http::{uri::PathAndQuery, Uri};
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::Value;

use super::{methods::scalar_string, ConnectVersion, ParseError, Selection, Variables};
use crate::Diagnostic;

/// The characters to percent-encode in an interpolated URL component.
pub const URL_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
const CONSTANT: &AsciiSet = &URL_COMPONENT
    .remove(b':')
    .remove(b'/')
    .remove(b'?')
    .remove(b'#')
    .remove(b'[')
    .remove(b']')
    .remove(b'@')
    .remove(b'!')
    .remove(b'$')
    .remove(b'&')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b'*')
    .remove(b'+')
    .remove(b',')
    .remove(b';')
    .remove(b'=')
    .remove(b'%');

/// A parsed URL or header value with JSONSelection expressions in braces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StringTemplate {
    parts: Vec<Part>,
    static_url_origin: bool,
}

/// The directive context that determines which URL forms are valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UrlKind {
    /// A source base URL, which may obtain its origin from configuration.
    Source,
    /// A relative URL resolved against a source.
    SourcedConnect,
    /// An absolute URL with a fixed HTTP or HTTPS origin.
    SourcelessConnect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Text(String),
    Expression { start: usize, selection: Selection },
}

/// Determines how template values are encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemplateMode {
    /// Percent-encodes each expression as a URL component.
    Url,
    /// Leaves the leading expression unencoded so it can supply the source URL origin.
    SourceUrl,
    /// Interpolates header values without percent-encoding.
    Header,
}

/// A template expression could not be evaluated or rendered as a string.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{reason} in template expression at byte {offset}")]
pub struct RenderError {
    /// The zero-based byte offset of the expression in the template.
    pub offset: usize,
    /// The reason the value cannot be rendered.
    pub reason: &'static str,
}

impl StringTemplate {
    /// Parses the template and each embedded selection for the specified Connect version.
    pub fn parse(source: &str, version: ConnectVersion) -> Result<Self, ParseError> {
        let mut offset = 0;
        let mut parts = Vec::new();
        while let Some(open) = source[offset..].find('{') {
            let start = offset + open + 1;
            if open != 0 {
                parts.push(Part::Text(
                    source[offset..start - 1].replace(['\t', '\n', '\x0C', '\r'], ""),
                ));
            }
            let mut braces = 0;
            let mut quote = None;
            let mut escaped = false;
            let mut comment = false;
            let end = source[start..]
                .bytes()
                .enumerate()
                .find_map(|(i, byte)| {
                    match byte {
                        _ if escaped => escaped = false,
                        b'\\' if quote.is_some() => escaped = true,
                        _ if quote == Some(byte) => quote = None,
                        _ if quote.is_some() => {}
                        b'"' | b'\'' if !comment => quote = Some(byte),
                        // comments can contain quotes but still end at the template boundary
                        b'#' => comment = true,
                        b'\n' => comment = false,
                        b'{' => braces += 1,
                        b'}' if braces == 0 => return Some(start + i),
                        b'}' => braces -= 1,
                        _ => {}
                    }
                    None
                })
                .ok_or_else(|| ParseError {
                    offset: start - 1,
                    reason: "unterminated template expression".into(),
                })?;
            let selection =
                Selection::parse(&source[start..end], version).map_err(|mut error| {
                    error.offset += start;
                    error
                })?;
            parts.push(Part::Expression { start, selection });
            offset = end + 1;
        }
        if offset < source.len() {
            parts.push(Part::Text(
                source[offset..].replace(['\t', '\n', '\x0C', '\r'], ""),
            ));
        }
        let static_url_origin = matches!(parts.first(), Some(Part::Text(prefix))
        if prefix.split_once("://").is_some_and(|(_, rest)| {
            parts.len() == 1 || rest.contains(['/', '?', '#'])
        }));
        Ok(Self {
            parts,
            static_url_origin,
        })
    }

    /// Iterates over the embedded selections in order of appearance.
    pub(crate) fn expressions(&self) -> impl Iterator<Item = &Selection> {
        self.expressions_with_offsets()
            .map(|(_, selection)| selection)
    }

    pub(crate) fn expressions_with_offsets(&self) -> impl Iterator<Item = (usize, &Selection)> {
        self.parts.iter().filter_map(|part| match part {
            Part::Expression { start, selection } => Some((*start, selection)),
            Part::Text(_) => None,
        })
    }

    /// Returns whether the scheme and authority are independent of template variables.
    pub fn has_static_url_origin(&self) -> bool {
        self.static_url_origin
    }

    /// Returns whether the template has a fixed HTTPS origin.
    pub fn has_static_https_origin(&self) -> bool {
        self.has_static_url_origin()
            && matches!(self.parts.first(), Some(Part::Text(prefix)) if prefix
                .split_once("://")
                .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https")))
    }

    /// Replaces expressions with `{}` and omits the origin, query and fragment for telemetry.
    pub fn telemetry_path_template(&self, absolute: bool) -> String {
        let mut path = String::new();
        let mut in_scheme = absolute;
        let mut in_authority = absolute;
        for part in &self.parts {
            let mut text = match part {
                Part::Text(text) => text.as_str(),
                Part::Expression { .. } if in_authority => continue,
                Part::Expression { .. } => "{}",
            };
            if in_scheme {
                let Some((_, rest)) = text.split_once("://") else {
                    continue;
                };
                text = rest;
                in_scheme = false;
            }
            if in_authority {
                let Some(end) = text.find(['/', '?', '#']) else {
                    continue;
                };
                text = &text[end..];
                in_authority = false;
            }
            if let Some(end) = text.find(['?', '#']) {
                path.push_str(&text[..end]);
                break;
            }
            path.push_str(text);
        }
        path
    }

    /// Returns whether this template contains any embedded selections.
    pub fn has_expressions(&self) -> bool {
        !matches!(self.parts.as_slice(), [] | [Part::Text(_)])
    }

    /// Checks the URL structure and variable restrictions before rendering.
    /// Returns the diagnostic code and reason if the template is invalid.
    pub fn validate_url(&self, kind: UrlKind) -> Result<(), Diagnostic> {
        if matches!(kind, UrlKind::Source)
            && self.expressions().any(|expr| {
                expr.variable_paths()
                    .iter()
                    .any(|path| !matches!(path.variable.as_str(), "config" | "env"))
            })
        {
            return Err(Diagnostic::new(
                "INVALID_URL",
                "http.baseURL",
                "source baseURL expressions may only read $config and $env",
            ));
        }
        let path = self
            .url_sample(kind)
            .map_err(|(code, reason)| Diagnostic::new(code, "", reason))?;
        if has_dot_segments(path.path()) {
            return Err(Diagnostic::new(
                "INVALID_URL",
                "",
                "URL path cannot contain dot segments",
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_composition_url(
        &self,
        kind: UrlKind,
    ) -> Result<(), (&'static str, &'static str)> {
        match kind {
            UrlKind::SourcedConnect => {
                if matches!(self.parts.first(), Some(Part::Text(prefix)) if prefix.starts_with("http://") || prefix.starts_with("https://"))
                {
                    Err((
                        "ABSOLUTE_CONNECT_URL_WITH_SOURCE",
                        "connect URL must be relative when a source is set",
                    ))
                } else {
                    Ok(())
                }
            }
            UrlKind::Source if self.has_expressions() => Ok(()),
            UrlKind::Source if !self.has_static_url_origin() => Err((
                "INVALID_URL_SCHEME",
                "expected an absolute HTTP or HTTPS URL",
            )),
            _ => self.url_sample(kind).map(|_| ()),
        }
    }

    fn url_sample(&self, kind: UrlKind) -> Result<PathAndQuery, (&'static str, &'static str)> {
        let mut sample = String::new();
        for part in &self.parts {
            match part {
                Part::Text(text) => sample.extend(utf8_percent_encode(text, CONSTANT)),
                Part::Expression { .. } => sample.push('1'),
            }
        }
        let sample = sample.split('#').next().unwrap_or_default();
        let path_and_query = match kind {
            UrlKind::SourcedConnect => {
                let path = sample.split('?').next().unwrap_or_default();
                if path.split('/').next().is_some_and(|p| p.contains(':')) {
                    return Err((
                        "ABSOLUTE_CONNECT_URL_WITH_SOURCE",
                        "connect URL must be relative when a source is set",
                    ));
                }
                PathAndQuery::try_from(if sample.starts_with('/') {
                    sample.to_owned()
                } else {
                    format!("/{sample}")
                })
                .map_err(|_| ("INVALID_URL", "invalid connect URL path or query"))?
            }
            UrlKind::Source
                if matches!(self.parts.first(), Some(Part::Expression { .. }))
                    && !sample.contains("://") =>
            {
                // an expression may provide the entire origin; check it after rendering.
                PathAndQuery::try_from(format!("/{sample}"))
                    .map_err(|_| ("INVALID_URL", "invalid source baseURL path or query"))?
            }
            _ => {
                if matches!(kind, UrlKind::SourcelessConnect) && !self.has_static_url_origin() {
                    let code = if sample.contains("://") {
                        "INVALID_URL"
                    } else {
                        "RELATIVE_CONNECT_URL_WITHOUT_SOURCE"
                    };
                    return Err((code, "connect URL requires a static HTTP(S) origin"));
                }
                let uri = sample
                    .parse::<Uri>()
                    .map_err(|_| ("INVALID_URL", "invalid HTTP(S) URL"))?;
                validate_http_origin(&uri).map_err(|reason| {
                    let code = if matches!(uri.scheme_str(), Some("http" | "https")) {
                        "INVALID_URL"
                    } else {
                        "INVALID_URL_SCHEME"
                    };
                    (code, reason)
                })?;
                uri.into_parts()
                    .path_and_query
                    .unwrap_or_else(|| PathAndQuery::from_static("/"))
            }
        };
        Ok(path_and_query)
    }

    /// Renders the template using only the supplied variables. Null and missing values become
    /// empty strings. The caller must validate the assembled URL or header before using it.
    /// Adds the number of mapping problems hit along the way to `problems`.
    pub fn render(
        &self,
        variables: &Variables<'_>,
        mode: TemplateMode,
        problems: &mut usize,
    ) -> Result<String, RenderError> {
        let mut output = String::new();
        for (index, part) in self.parts.iter().enumerate() {
            let rendered;
            let (text, encoding) = match part {
                Part::Text(text) => (text, CONSTANT),
                Part::Expression { start, selection } => {
                    rendered = selection
                        .apply(&Value::Null, variables, problems)
                        .and_then(|value| scalar_string(value.as_ref().unwrap_or(&Value::Null)))
                        .map_err(|reason| RenderError {
                            offset: *start,
                            reason,
                        })?;
                    (&rendered, URL_COMPONENT)
                }
            };
            match mode {
                TemplateMode::Header => output.push_str(text),
                TemplateMode::SourceUrl
                    if index == 0 && matches!(part, Part::Expression { .. }) =>
                {
                    output.push_str(text);
                }
                _ => output.extend(utf8_percent_encode(text, encoding)),
            }
        }
        Ok(output)
    }
}

/// Requires an HTTP or HTTPS scheme and a nonempty host.
pub fn validate_http_origin(uri: &Uri) -> Result<(), &'static str> {
    if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.host().is_none_or(str::is_empty) {
        return Err("URL requires an HTTP(S) scheme and host");
    }
    Ok(())
}

/// Returns whether the path contains a `.` or `..` segment, including encoded forms.
pub fn has_dot_segments(path: &str) -> bool {
    path.split('/').any(|segment| {
        // encoding dot segments doesn't stop every server from treating them as navigation.
        let mut bytes = percent_decode_str(segment);
        bytes.next() == Some(b'.')
            && match bytes.next() {
                None => true,
                Some(b'.') => bytes.next().is_none(),
                _ => false,
            }
    })
}
