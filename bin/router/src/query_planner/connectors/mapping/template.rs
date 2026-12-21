use std::borrow::Cow;

use percent_encoding::utf8_percent_encode;

use super::{
    scalar_string, At, Json, Part, SelectionExt, StringTemplate, Variables, URL_COMPONENT, URL_TEXT,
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

// shortcut: limit each subscription to 100 channels, make configurable when providers need different limits
const MAX_CHANNELS: usize = 100;

/// A channel template exceeded a subscription fan-out limit.
#[derive(Debug, PartialEq)]
pub(crate) enum ChannelError {
    /// More than one expression evaluated to a list in a single template.
    MultipleLists,
    /// The subscription rendered more than 100 distinct channels.
    TooMany,
}

pub(crate) trait TemplateExt {
    /// Renders the template using only the supplied variables. Null and missing values become
    /// empty strings. The caller must validate the assembled URL or header before using it.
    /// Adds the number of mapping problems hit along the way to `problems`.
    fn render(
        &self,
        variables: &Variables<'_, '_>,
        mode: TemplateMode,
        problems: &mut usize,
    ) -> Result<String, RenderError>;

    /// Returns whether the template has a fixed HTTPS origin.
    fn has_static_https_origin(&self) -> bool;

    /// Replaces expressions with `{}` and omits the origin, query and fragment for telemetry.
    fn telemetry_path_template(&self, absolute: bool) -> String;
}

impl TemplateExt for StringTemplate {
    fn render(
        &self,
        variables: &Variables<'_, '_>,
        mode: TemplateMode,
        problems: &mut usize,
    ) -> Result<String, RenderError> {
        let mut output = String::new();
        for (index, part) in self.parts().iter().enumerate() {
            let rendered;
            let (text, encoding) = match part {
                Part::Text(text) => (Cow::Borrowed(text.as_str()), URL_TEXT),
                Part::Expression { start, selection } => {
                    let error = |reason| RenderError {
                        offset: *start,
                        reason,
                    };
                    rendered = selection
                        .apply(At::Built(&Json::Null), variables, problems)
                        .map_err(error)?
                        .unwrap_or(Json::Null);
                    let text = scalar_string(rendered.at()).map_err(error)?;
                    (text, URL_COMPONENT)
                }
            };
            match mode {
                TemplateMode::Header => output.push_str(&text),
                TemplateMode::SourceUrl
                    if index == 0 && matches!(part, Part::Expression { .. }) =>
                {
                    output.push_str(&text);
                }
                _ => output.extend(utf8_percent_encode(&text, encoding)),
            }
        }
        Ok(output)
    }

    fn has_static_https_origin(&self) -> bool {
        self.has_static_url_origin()
            && matches!(self.parts().first(), Some(Part::Text(prefix)) if prefix
                .split_once("://")
                .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https")))
    }

    fn telemetry_path_template(&self, absolute: bool) -> String {
        let mut path = String::new();
        let mut in_scheme = absolute;
        let mut in_authority = absolute;
        for part in self.parts() {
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
}
