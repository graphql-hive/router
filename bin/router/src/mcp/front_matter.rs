//! Tool metadata lives in GraphQL descriptions. A description may start with a YAML block
//! between two `---` lines, the rest is prose for the model:
//!
//! ```graphql
//! """
//! ---
//! name: get_user
//! ---
//! Look up a user by id.
//! """
//! query GetUser { ... }
//! ```

use serde::Deserialize;
use std::collections::BTreeMap;

/// What a description holds once the front matter is split off.
#[derive(Debug, PartialEq)]
pub struct Described<T> {
    pub meta: T,
    /// The text for the model, front matter removed and trimmed. `None` when there's none.
    pub prose: Option<String>,
}

/// Front matter on an operation.
#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct OperationMeta {
    pub name: Option<String>,
    pub title: Option<String>,
    #[serde(default)]
    pub annotations: Annotations,
    pub output_path: Option<String>,
    pub output_schema: Option<bool>,
    pub meta: Option<BTreeMap<String, serde_json::Value>>,
}

/// MCP tool hints. Unset ones are filled in from the operation type.
#[derive(Debug, Default, Deserialize, PartialEq, Clone)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Annotations {
    pub read_only_hint: Option<bool>,
    pub destructive_hint: Option<bool>,
    pub idempotent_hint: Option<bool>,
    pub open_world_hint: Option<bool>,
}

/// Front matter on a variable.
#[derive(Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct VariableMeta {
    pub examples: Option<Vec<serde_json::Value>>,
    /// A VRL expression. The variable gets its value from it, never from the agent.
    pub inject: Option<String>,
}

const FENCE: &str = "---";

/// Splits a description into its front matter and prose. No description, or one without a
/// leading `---` line, means default metadata and the whole text as prose.
pub fn parse<T>(description: Option<&str>) -> Result<Described<T>, String>
where
    T: Default + for<'de> Deserialize<'de>,
{
    let Some(description) = description else {
        return Ok(Described {
            meta: T::default(),
            prose: None,
        });
    };

    let Some((yaml, rest)) = split(description) else {
        return Ok(Described {
            meta: T::default(),
            prose: non_empty(description),
        });
    };

    // an empty block is fine, YAML reads it as null
    let meta = if yaml.trim().is_empty() {
        T::default()
    } else {
        serde_yaml_ng::from_str(yaml).map_err(|err| format!("invalid front matter: {err}"))?
    };

    Ok(Described {
        meta,
        prose: non_empty(rest),
    })
}

/// Returns `(yaml, rest)` when the text starts with a `---` line and has a closing one.
fn split(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    let after_open = text.strip_prefix(FENCE)?;
    // `---` has to be the whole first line, `---foo` is prose
    let after_open = after_open
        .strip_prefix('\n')
        .or_else(|| after_open.strip_prefix("\r\n"))?;

    let mut offset = 0;
    for line in after_open.split_inclusive('\n') {
        if line.trim_end() == FENCE {
            return Some((&after_open[..offset], &after_open[offset + line.len()..]));
        }
        offset += line.len();
    }
    None
}

fn non_empty(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_description() {
        let d = parse::<OperationMeta>(None).unwrap();
        assert_eq!(d.meta, OperationMeta::default());
        assert_eq!(d.prose, None);
    }

    #[test]
    fn prose_only() {
        let d = parse::<OperationMeta>(Some("  Gets a user.  ")).unwrap();
        assert_eq!(d.meta, OperationMeta::default());
        assert_eq!(d.prose.as_deref(), Some("Gets a user."));
    }

    #[test]
    fn front_matter_and_prose() {
        let d = parse::<OperationMeta>(Some(
            "---\nname: get_user\nannotations:\n  openWorldHint: false\n---\nGets a user.\n\nUse it for X.",
        ))
        .unwrap();
        assert_eq!(d.meta.name.as_deref(), Some("get_user"));
        assert_eq!(d.meta.annotations.open_world_hint, Some(false));
        assert_eq!(d.prose.as_deref(), Some("Gets a user.\n\nUse it for X."));
    }

    #[test]
    fn empty_block() {
        let d = parse::<OperationMeta>(Some("---\n---\nHi")).unwrap();
        assert_eq!(d.meta, OperationMeta::default());
        assert_eq!(d.prose.as_deref(), Some("Hi"));
    }

    #[test]
    fn block_without_prose() {
        let d = parse::<VariableMeta>(Some("---\ninject: .request.jwt.claims.sub\n---")).unwrap();
        assert_eq!(d.meta.inject.as_deref(), Some(".request.jwt.claims.sub"));
        assert_eq!(d.prose, None);
    }

    #[test]
    fn dashes_inside_prose_are_prose() {
        let d = parse::<OperationMeta>(Some("Gets a user.\n---\nname: nope\n---")).unwrap();
        assert_eq!(d.meta, OperationMeta::default());
        assert!(d.prose.unwrap().contains("name: nope"));
    }

    #[test]
    fn unclosed_block_is_prose() {
        let d = parse::<OperationMeta>(Some("---\nname: x\nno closing fence")).unwrap();
        assert_eq!(d.meta, OperationMeta::default());
        assert!(d.prose.is_some());
    }

    #[test]
    fn unknown_key_is_an_error() {
        let err = parse::<OperationMeta>(Some("---\nnmae: typo\n---")).unwrap_err();
        assert!(err.contains("nmae"), "{err}");
    }

    #[test]
    fn bad_yaml_is_an_error() {
        assert!(parse::<OperationMeta>(Some("---\nname: [\n---")).is_err());
    }
}
