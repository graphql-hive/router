//! Legacy fetch transport scaffolding. The composed declaration loader no longer builds these
//! transport plans; they will be removed with expansion into synthetic subgraphs.

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::query_planner::{
    ast::{
        merge_path::{MergePath, Segment},
        selection_item::SelectionItem,
        selection_set::{FieldSelection, SelectionSet},
        type_aware_selection::TypeAwareSelection,
    },
    graph::{node::Node, Graph},
    planner::{
        fetch::fetch_step_data::{FetchStepData, FetchStepKind},
        tree::query_tree_node::QueryTreeNode,
    },
    state::supergraph_state::{SupergraphDefinition, SupergraphState},
};

/// Stable key for a connector-backed field (used when a cached plan JSON drops `Arc` transport).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorFetchKey {
    pub subgraph: String,
    pub parent_type: String,
    pub field: String,
}

/// Lookup field for `$this` / type-level `@connect` (matches Apollo entity connector fetches).
pub const ENTITY_CONNECTOR_FIELD: &str = "__entity";

pub use super::connectors::ConnectorHttpMethod;

#[derive(Debug, Clone)]
pub struct ConnectorTransportPlan {
    pub method: ConnectorHttpMethod,
    pub path: String,
    /// `@connect(source:)` name from the composed schema (e.g. `ecomm`).
    pub source_name: Option<String>,
}

impl ConnectorTransportPlan {
    /// Apollo Router-style single label: `{subgraph}.{source} http: GET /path`.
    pub fn apollo_plan_label(&self, subgraph: &str) -> String {
        match self.source_name.as_deref() {
            Some(s) if !s.is_empty() => format!(
                "{}.{} http: {} {}",
                subgraph,
                s,
                self.method.as_str(),
                self.path
            ),
            _ => format!("{} http: {} {}", subgraph, self.method.as_str(), self.path),
        }
    }
}

/// Legacy lookup for fetch-attached connector transports.
#[derive(Debug)]
pub struct ConnectorPlanBook {
    by_key: HashMap<ConnectorFetchKey, Arc<ConnectorTransportPlan>>,
}

impl ConnectorPlanBook {
    pub fn get(&self, key: &ConnectorFetchKey) -> Option<Arc<ConnectorTransportPlan>> {
        self.by_key.get(key).cloned()
    }
}

/// `_entities`-style fetches: one input concrete type (e.g. `Product`) → lookup [`ENTITY_CONNECTOR_FIELD`].
pub fn entity_connector_field_hint(step: &FetchStepData) -> Option<(String, String, String)> {
    if !step.is_entity_call() {
        return None;
    }
    if step.input.iter().count() != 1 {
        return None;
    }
    let (parent_type, _) = step.input.iter().next()?;
    Some((
        step.service_name.0.clone(),
        parent_type.clone(),
        ENTITY_CONNECTOR_FIELD.to_string(),
    ))
}

/// List field + element type for connector split: prefers an explicit inline `... on Elem` after
/// [`Segment::List`], otherwise uses the field edge head (e.g. `Product` for `variants` on
/// `[Product]` without a fragment in the merge path).
pub fn list_field_and_element_type_for_connector_split(
    graph: &Graph,
    query_node: &QueryTreeNode,
    fetch_path: &MergePath,
) -> Option<(String, String)> {
    if let Some(t) = list_root_field_and_element_type_from_fetch_path(fetch_path) {
        return Some(t);
    }
    let s = &fetch_path.inner;
    let i = s.iter().position(|seg| matches!(seg, Segment::List))?;
    let list_field = match i.checked_sub(1).and_then(|j| s.get(j)) {
        Some(Segment::Field(name, _, _)) => name.field_name().to_string(),
        _ => return None,
    };
    let edge_ix = query_node.edge_from_parent?;
    let head_ix = graph.get_edge_head(&edge_ix).ok()?;
    let head_node = graph.node(head_ix).ok()?;
    let Node::SubgraphType(t) = head_node else {
        return None;
    };
    Some((list_field, t.name.to_string()))
}

/// After a list segment in `fetch_path`, returns the list field name and element concrete type.
pub fn list_root_field_and_element_type_from_fetch_path(
    fetch_path: &MergePath,
) -> Option<(String, String)> {
    let s = &fetch_path.inner;
    for (i, seg) in s.iter().enumerate() {
        if matches!(seg, Segment::List) {
            let list_field = match i.checked_sub(1).and_then(|j| s.get(j)) {
                Some(Segment::Field(name, _, _)) => name.field_name().to_string(),
                _ => continue,
            };
            let elem = s.iter().skip(i + 1).find_map(|seg| match seg {
                Segment::TypeCondition(types, _) => types.iter().next().cloned(),
                _ => None,
            })?;
            return Some((list_field, elem));
        }
    }
    None
}

fn parent_type_of_list_field(
    supergraph: &SupergraphState,
    fetch_path: &MergePath,
    list_field: &str,
) -> String {
    let Some(i) = fetch_path
        .inner
        .iter()
        .position(|s| matches!(s, Segment::Field(n, _, _) if n.field_name() == list_field))
    else {
        return supergraph.query_type.clone();
    };
    if i == 0 {
        return supergraph.query_type.clone();
    }
    match fetch_path.inner.get(i - 1) {
        Some(Segment::TypeCondition(types, _)) => types
            .iter()
            .next()
            .cloned()
            .unwrap_or_else(|| supergraph.query_type.clone()),
        _ => supergraph.query_type.clone(),
    }
}

/// Top-level field names a list `@connect` exposes on each element (from `selection`, first `{...}` block).
pub fn query_field_connector_list_field_coverage(
    supergraph: &SupergraphState,
    parent_type_name: &str,
    list_field_name: &str,
) -> Option<std::collections::HashSet<String>> {
    let def = supergraph.definitions.get(parent_type_name)?;
    let obj = match def {
        SupergraphDefinition::Object(o) => o,
        _ => return None,
    };
    let field = obj.fields.get(list_field_name)?;
    let jd = field.join_directives.iter().find(|d| d.name == "connect")?;
    let args = jd.args.as_ref()?;
    let sel = args.get("selection")?.as_str()?;
    Some(parse_connector_list_top_level_field_names(sel))
}

fn parse_connector_list_top_level_field_names(
    selection: &str,
) -> std::collections::HashSet<String> {
    use std::collections::HashSet;
    let mut out = HashSet::new();
    let rest = selection.trim();
    let body = if let Some(idx) = rest.find('{') {
        &rest[idx + 1..]
    } else {
        rest
    };
    let end = body.find('}').unwrap_or(body.len());
    let inner = body[..end].trim();
    for token in inner.split_whitespace() {
        let t = token.trim();
        if t.is_empty() || t.starts_with('$') || t.contains('{') {
            continue;
        }
        let name = t.split(':').next().unwrap_or(t).trim();
        if !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_') {
            out.insert(name.to_string());
        }
    }
    out
}

/// When under a list whose root field has a `@connect` selection, fields not listed there need the
/// element type's `$this` connector (`__entity` book entry) — same split Apollo Router uses.
pub fn should_split_field_to_connector_entity_fetch(
    graph: &Graph,
    query_node: &QueryTreeNode,
    supergraph: &SupergraphState,
    connector_book: Option<&ConnectorPlanBook>,
    fetch_path: &MergePath,
    parent_fetch_subgraph: &crate::query_planner::state::supergraph_state::SubgraphName,
    field_name: &str,
) -> bool {
    let Some(book) = connector_book else {
        return false;
    };
    let Some((list_field, elem_type)) =
        list_field_and_element_type_for_connector_split(graph, query_node, fetch_path)
    else {
        return false;
    };
    let parent_ty = parent_type_of_list_field(supergraph, fetch_path, list_field.as_str());
    let Some(coverage) =
        query_field_connector_list_field_coverage(supergraph, &parent_ty, &list_field)
    else {
        return false;
    };
    if coverage.contains(field_name) {
        return false;
    }
    book.get(&ConnectorFetchKey {
        subgraph: parent_fetch_subgraph.0.clone(),
        parent_type: elem_type,
        field: ENTITY_CONNECTOR_FIELD.to_string(),
    })
    .is_some()
}

/// Federation `@key` fields as `_entities` input for `typename` on subgraph `subgraph_name`.
pub fn join_type_entity_key_selection<'a>(
    supergraph: &'a SupergraphState,
    subgraph_name: &str,
    typename: &str,
) -> Option<TypeAwareSelection<'a>> {
    let graph_id = supergraph
        .known_subgraphs
        .iter()
        .find(|(_, n)| n.as_str() == subgraph_name)?
        .0
        .clone();
    let def = supergraph.definitions.get(typename)?;
    let obj = match def {
        SupergraphDefinition::Object(o) => o,
        _ => return None,
    };
    let jt = obj.join_type.iter().find(|j| j.graph_id == graph_id)?;
    let key_fieldset = jt.key.as_ref()?.trim();
    if key_fieldset.is_empty() {
        return None;
    }
    // Minimal: first field name token (supports `id` or `id organizationId` by taking first word).
    let key_name = key_fieldset
        .split(|c: char| c.is_whitespace() || c == '|')
        .find(|s| !s.is_empty())?
        .trim_matches(|c| c == '"' || c == '`' || c == '{' || c == '}');
    if key_name.is_empty() {
        return None;
    }
    let mut items = vec![SelectionItem::Field(FieldSelection::new_typename())];
    items.push(SelectionItem::Field(FieldSelection {
        name: key_name.to_string(),
        alias: None,
        selections: SelectionSet::default(),
        arguments: None,
        skip_if: None,
        include_if: None,
        omit_from_response: false,
    }));
    Some(TypeAwareSelection {
        type_name: obj.name.as_str(),
        selection_set: SelectionSet { items },
    })
}

/// For root fetches, returns `(parent_type, field_name)` when the subgraph operation is a single field.
pub fn root_connector_field_hint(step: &FetchStepData) -> Option<(String, String)> {
    if step.kind != FetchStepKind::Root || step.is_entity_call() {
        return None;
    }
    let (parent_type, _) = step.input.iter().next()?;
    let selection_set = step.output.to_root_selection_set(parent_type);
    let first = selection_set.items.first()?;
    match first {
        SelectionItem::Field(f) => Some((parent_type.clone(), f.name.clone())),
        _ => None,
    }
}
