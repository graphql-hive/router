use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::Value;

use super::{methods::scalar_string, ConnectVersion, ParseError, Problem, Selection, Variables};

const INTERPOLATED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
const CONSTANT: &AsciiSet = &INTERPOLATED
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
pub struct StringTemplate(Vec<Part>);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Text(String),
    Expression { start: usize, selection: Selection },
}

/// Determines whether template values are URL-encoded or rendered as plain header text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemplateMode {
    Url,
    Header,
}

/// A template expression evaluated to a value that cannot be rendered as a string.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{reason} in template expression at byte {offset}")]
pub struct RenderError {
    pub offset: usize,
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
                .char_indices()
                .find_map(|(i, ch)| {
                    if comment {
                        comment = ch != '\n';
                    } else if let Some(delimiter) = quote {
                        if escaped {
                            escaped = false;
                        } else if ch == '\\' {
                            escaped = true;
                        } else if ch == delimiter {
                            quote = None;
                        }
                    } else {
                        match ch {
                            '#' => comment = true,
                            '\'' | '"' => quote = Some(ch),
                            '{' => braces += 1,
                            '}' if braces == 0 => return Some(start + i),
                            '}' => braces -= 1,
                            _ => {}
                        }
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
        Ok(Self(parts))
    }

    /// Iterates over the embedded selections in order of appearance.
    pub fn expressions(&self) -> impl Iterator<Item = &Selection> {
        self.0.iter().filter_map(|part| match part {
            Part::Expression { selection, .. } => Some(selection),
            Part::Text(_) => None,
        })
    }

    /// Renders the template using only the supplied variables. Null and missing values become
    /// empty strings. The caller must validate the assembled URL or header before using it.
    pub fn render(
        &self,
        variables: &Variables,
        mode: TemplateMode,
    ) -> Result<(String, Vec<Problem>), RenderError> {
        let mut output = String::new();
        let mut problems = Vec::new();
        for part in &self.0 {
            let rendered;
            let (text, encoding) = match part {
                Part::Text(text) => (text, CONSTANT),
                Part::Expression { start, selection } => {
                    let (value, diagnostics) = selection.apply(&Value::Null, variables);
                    problems.extend(diagnostics);
                    rendered = scalar_string(value.as_ref().unwrap_or(&Value::Null)).map_err(
                        |reason| RenderError {
                            offset: *start,
                            reason,
                        },
                    )?;
                    (&rendered, INTERPOLATED)
                }
            };
            if mode == TemplateMode::Url {
                output.extend(utf8_percent_encode(text, encoding));
            } else {
                output.push_str(text);
            }
        }
        Ok((output, problems))
    }
}
