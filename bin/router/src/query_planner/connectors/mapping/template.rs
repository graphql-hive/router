use percent_encoding::utf8_percent_encode;
use serde_json::Value;

use super::{
    scalar_string, Part, SelectionExt, StringTemplate, Variables, URL_COMPONENT, URL_TEXT,
};

/// Determines how template values are encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TemplateMode {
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
pub(crate) struct RenderError {
    /// The zero-based byte offset of the expression in the template.
    pub offset: usize,
    /// The reason the value cannot be rendered.
    pub reason: &'static str,
}

pub(crate) trait TemplateExt {
    /// Renders the template using only the supplied variables. Null and missing values become
    /// empty strings. The caller must validate the assembled URL or header before using it.
    /// Adds the number of mapping problems hit along the way to `problems`.
    fn render(
        &self,
        variables: &Variables<'_>,
        mode: TemplateMode,
        problems: &mut usize,
    ) -> Result<String, RenderError>;
}

impl TemplateExt for StringTemplate {
    fn render(
        &self,
        variables: &Variables<'_>,
        mode: TemplateMode,
        problems: &mut usize,
    ) -> Result<String, RenderError> {
        let mut output = String::new();
        for (index, part) in self.parts().iter().enumerate() {
            let rendered;
            let (text, encoding) = match part {
                Part::Text(text) => (text, URL_TEXT),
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
