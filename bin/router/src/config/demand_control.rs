use std::collections::HashMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::primitives::http_header::HttpHeaderName;

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DemandControlConfig {
    /// Enable demand control processing. Must be `true` for any cost estimation,
    /// enforcement or telemetry to take effect.
    pub enabled: bool,

    /// Configuration for operation cost limits.
    ///
    /// This controls the maximum cost allowed for a single operation executed against the Router, based on the estimated value.
    /// When the estimated cost exceeds this value, the request is rejected before any subgraph is contacted.
    pub operation_cost: OperationCostConfig,

    /// The default list size to use when `@listSize` is not specified in the schema.
    #[serde(default = "DefaultListSizeConfig::default")]
    pub default_list_size: DefaultListSizeConfig,

    /// Subgraph cost limit configuration, including the mode to use for subgraph budget enforcement.
    pub subgraphs_budget: SubgraphsBudgetConfig,

    /// How actual cost is computed after execution.
    ///
    /// - `by_subgraph` (default): sum the cost computed per individual subgraph
    ///   fetch responses.
    /// - `by_response_shape`: walk the merged supergraph response and reapply
    ///   the static cost rules. Does not account for intermediate subgraph
    ///   work.
    ///
    /// Note: the "actual" value calculated in any mode is not used for enforcment.
    #[serde(default)]
    pub actual_cost_mode: DemandControlActualCostMode,

    /// Costs used where the schema sets no `@cost`, in both the estimated and the actual cost,
    /// except `mutation`, which only adds to the estimate.
    #[serde(default)]
    pub default_costs: DemandControlDefaultCosts,

    /// How fragments on a union or an interface are costed, in both the estimated and the
    /// actual cost.
    ///
    /// - `sum` (default): the fields of every fragment add up, though an object only gets those
    ///   of its own type. A field selected in more than one place, like `id` and
    ///   `... on User { id }`, counts for each, unless the router merges them into one selection.
    /// - `max`: an object is of one type, so it costs as much as its costliest type's fields,
    ///   and a field selected twice counts once.
    #[serde(default)]
    pub abstract_types: DemandControlAbstractTypes,
}

/// How fragments on a union or an interface are costed
#[derive(Default, Debug, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DemandControlAbstractTypes {
    /// The fields of every fragment add up, a field selected in several of them counts for each
    /// that the router doesn't merge
    #[default]
    Sum,
    /// The costliest type's fields, a field selected twice counts once
    Max,
}

/// Costs used where the schema sets no `@cost`. `__typename` is always free.
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
#[non_exhaustive]
pub struct DemandControlDefaultCosts {
    /// Added once for every mutation sent to a subgraph, to the estimated cost only. Defaults to
    /// `10`.
    pub mutation: u64,
    /// Every scalar returned, built-in ones (`String`, `Int`, `Float`, `Boolean`, `ID`) included.
    /// Defaults to `0`.
    pub scalar: u64,
    /// Every enum value returned. Defaults to `0`.
    #[serde(rename = "enum")]
    pub enum_value: u64,
    /// Every input object passed as an argument, on top of the `@cost` of its fields.
    /// Defaults to `1`.
    pub input_object: u64,
}

impl Default for DemandControlDefaultCosts {
    fn default() -> Self {
        Self {
            mutation: 10,
            scalar: 0,
            enum_value: 0,
            input_object: 1,
        }
    }
}

/// Default header name used to expose the configured `max` cost limit when
/// `max` is set to `true`.
const DEFAULT_MAX_HEADER_NAME: &str = "X-Cost-Max";
/// Default header name used to expose the estimated cost when `estimated` is
/// set to `true`.
const DEFAULT_ESTIMATED_HEADER_NAME: &str = "X-Cost-Estimated";
/// Default header name used to expose the actual cost when `actual` is set to
/// `true`.
const DEFAULT_ACTUAL_HEADER_NAME: &str = "X-Cost-Actual";

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OperationCostConfig {
    /// The maximum cost allowed for a single operation, based on the estimated value.
    ///
    /// When the estimated cost exceeds this value, the request is rejected before any subgraph is contacted.
    pub max: u64,

    // Controls what happens when a cost estimation limit is exceeded.
    ///
    /// - `enforce`: reject the incoming request when a limit is breached.
    /// - `measure`: never reject. Cost is still computed, result codes are
    ///   recorded in telemetry (trace, logs, metrics), but no request is
    ///   blocked. Useful for shadowing a limit in production before switching
    ///   to `enforce`.
    pub mode: DemandControlMode,

    /// The headers to expose in the response.
    /// Headers are exposed in the response, in both cases when the request is rejected or when it is allowed to proceed.
    ///
    /// Defaults to none.
    #[serde(default = "DemandControlExposeHeadersConfig::default")]
    pub expose_headers: DemandControlExposeHeadersConfig,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[derive(Default)]
#[non_exhaustive]
pub struct DemandControlExposeHeadersConfig {
    #[serde(default, deserialize_with = "deserialize_max_header")]
    pub max: Option<HttpHeaderName>,
    #[serde(default, deserialize_with = "deserialize_estimated_header")]
    pub estimated: Option<HttpHeaderName>,
    #[serde(default, deserialize_with = "deserialize_actual_header")]
    pub actual: Option<HttpHeaderName>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum HeaderNameOrBool {
    Bool(bool),
    Name(String),
}

/// Deserializes an expose-header field that may be set to a boolean or an
/// explicit header name:
///
/// - `true` -> `Some(default_header_name)`
/// - `false` -> `None`
/// - `"X-My-Header"` -> `Some("X-My-Header")`
///
fn deserialize_header_name_or_bool<'de, D>(
    deserializer: D,
    default_header_name: &'static str,
) -> Result<Option<HttpHeaderName>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match HeaderNameOrBool::deserialize(deserializer)? {
        HeaderNameOrBool::Bool(true) => Ok(Some(
            HttpHeaderName::new(default_header_name).map_err(serde::de::Error::custom)?,
        )),
        HeaderNameOrBool::Bool(false) => Ok(None),
        HeaderNameOrBool::Name(name) => Ok(Some(
            HttpHeaderName::new(name).map_err(serde::de::Error::custom)?,
        )),
    }
}

fn deserialize_max_header<'de, D>(deserializer: D) -> Result<Option<HttpHeaderName>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_header_name_or_bool(deserializer, DEFAULT_MAX_HEADER_NAME)
}

fn deserialize_estimated_header<'de, D>(deserializer: D) -> Result<Option<HttpHeaderName>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_header_name_or_bool(deserializer, DEFAULT_ESTIMATED_HEADER_NAME)
}

fn deserialize_actual_header<'de, D>(deserializer: D) -> Result<Option<HttpHeaderName>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_header_name_or_bool(deserializer, DEFAULT_ACTUAL_HEADER_NAME)
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum DemandControlMode {
    Enforce,
    Measure,
}

#[derive(Default, Debug, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DemandControlActualCostMode {
    /// Computes the cost of each subgraph response and sums them to get the
    /// total query cost. This is the default and preferred mode.
    #[default]
    BySubgraph,
    /// Computes the cost based on the final shape of the merged response.
    /// Does not account for intermediate subgraph work. This was the only
    /// option prior to `by_subgraph`.
    ByResponseShape,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct SubgraphsBudgetConfig {
    /// The mode to use for subgraph budget enforcement.
    ///
    /// In `mode: enforce`, when a subgraph limit is exceeded:
    /// - The router **continues** executing the rest of the query plan.
    /// - The specific subgraph fetch is skipped and a `SUBGRAPH_COST_ESTIMATED_TOO_EXPENSIVE` error is added to the response.
    /// - The fetch call assumes error, and returns `null` as subgraph response.
    ///
    /// This kind of enforcement is applied to each subgraph fetch individually, during execution,
    /// in order to prevent false-positives from exceeding the limit.
    ///
    /// In `mode: measure`, subgraph limits are never enforced.
    pub mode: DemandControlMode,
    /// Default limit configuration applied to every subgraph unless overridden.
    pub all: Option<usize>,
    /// Per-subgraph overrides. Keys are subgraph names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subgraphs: Option<HashMap<String, usize>>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[derive(Default)]
#[non_exhaustive]
pub struct DefaultListSizeConfig {
    /// Default list size for fields in the supergraph that have no `@listSize` directive.
    pub all: Option<usize>,
    /// Per-subgraph overrides. Keys are subgraph names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subgraphs: Option<HashMap<String, usize>>,
}
