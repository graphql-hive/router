use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::Hash;
use std::sync::Arc;

use graphql_tools::validation::walkable;
use hive_router::schemas::LoadedSchemas;
use hive_router::{
    executor::{
        program::{Atom, ExecutionProgram, Key, NO_CLASS},
        projection::plan::layout::EntryKind,
    },
    pipeline::progressive_override::RequestOverrideContext,
    query_planner::{
        federation_spec::join_field::{OverrideLabel, PERCENTAGE_SCALE_FACTOR},
        planner::{
            doc::{ParseError, Parsed},
            plan_nodes::planning::{
                BatchFetchNode, DeferDependency, FetchContext, FetchId, FetchNode, FlattenNodePath,
                PlanNode, QueryPlan,
            },
            schema::{Schema, NONE},
        },
        state::supergraph_state::SupergraphState,
        utils::cancellation::CancellationToken,
        PlannerSchemas,
    },
    Blake3Hasher,
};
use napi::{Task, Unknown};
use serde::{Serialize, Serializer};

#[derive(Debug, thiserror::Error)]
pub enum QueryPlanError {
    #[error("Failed to parse query: {0}")]
    QueryParse(#[from] ParseError),
    #[error("Failed to plan query: {0}")]
    Plan(String),
    #[error("Failed to plan query: cancelled")]
    Cancelled,
}

/// The supergraph as the planner reads it
pub struct Planner {
    pub schemas: LoadedSchemas,
    /// `maxAliasesPerRequest`, then per subgraph
    pub max_aliases: Option<usize>,
    pub subgraph_max_aliases: HashMap<String, usize>,
    /// Plan entity reuse and show it on the fetches (`entityReuse`)
    pub entity_reuse: bool,
}

impl Planner {
    pub fn planner_schemas(&self) -> &PlannerSchemas<'_> {
        &self.schemas.get().planner
    }

    /// The subgraph's alias limit, `None` without one. 0 counts as 1
    fn alias_limit(&self, subgraph: &str) -> Option<usize> {
        let limit = self
            .subgraph_max_aliases
            .get(subgraph)
            .copied()
            .or(self.max_aliases)?;
        Some(limit.max(1))
    }

    pub fn supergraph(&self) -> &SupergraphState<'_> {
        &self.schemas.get().supergraph_state
    }

    /// The override labels the request turns on
    fn labels(&self, active_labels: HashSet<String>, percentage_value: f64) -> u64 {
        self.planner_schemas()
            .active_label_mask(&RequestOverrideContext {
                active_flags: active_labels,
                percentage_value: (percentage_value * (PERCENTAGE_SCALE_FACTOR as f64)) as u64,
            })
    }
}

impl From<QueryPlanError> for napi::Error {
    fn from(value: QueryPlanError) -> Self {
        napi::Error::from_reason(value.to_string())
    }
}

/// Same key, same plan: the text, the operation picked out of it and the override labels on,
/// all the planner reads from a request. Like the router, the key is the text as written.
pub fn compute_cache_key(
    planner: &Planner,
    query: &str,
    operation_name: Option<&str>,
    active_labels: HashSet<String>,
    percentage_value: f64,
) -> String {
    let mut hasher = Blake3Hasher::default();
    query.hash(&mut hasher);
    operation_name.hash(&mut hasher);
    planner
        .labels(active_labels, percentage_value)
        .hash(&mut hasher);
    hasher.finish_u128().to_string()
}

pub fn query_plan(
    planner: &Planner,
    query: &str,
    operation_name: Option<&str>,
    active_labels: HashSet<String>,
    percentage_value: f64,
    cancellation_token: &CancellationToken,
) -> core::result::Result<JsQueryPlan, QueryPlanError> {
    let parsed = Parsed::new(query.into())?;
    // nobody validated the operation: planning never ends on a fragment that spreads itself
    walkable(parsed.doc()).map_err(|why| QueryPlanError::Plan(why.error().message))?;
    let labels = planner.labels(active_labels, percentage_value);
    if cancellation_token.bail_if_cancelled().is_err() {
        return Err(QueryPlanError::Cancelled);
    }
    // one plan and one response, like a router without `@defer`: the deferred fields are
    // planned and written with the rest
    let schemas = planner.planner_schemas();
    let (planned, asked) = schemas.with_asked_labels(|| {
        schemas.plan_and_program(
            &parsed,
            operation_name,
            planner.supergraph(),
            labels,
            &|sg| planner.alias_limit(sg).unwrap_or(usize::MAX),
            planner.entity_reuse,
        )
    });
    let (plan, program) = planned.map_err(QueryPlanError::Plan)?;
    if reads_undeclared(&program, declared(&parsed, operation_name)) {
        return Err(QueryPlanError::Plan(
            "an @include or @skip uses a variable the operation doesn't declare".into(),
        ));
    }
    let overrides = JsOverrides::new(asked);
    let schema = schemas.schema();
    let context_groups = program
        .requests
        .iter()
        .map(|r| {
            let ctx = r.ctx.as_ref()?;
            if ctx.one_per_wave {
                return Some(1);
            }
            // no limit for the subgraph: every group in one request
            planner.alias_limit(&r.sg_name)?;
            u32::try_from(ctx.waves_per_request).ok()
        })
        .collect();
    Ok(JsQueryPlan {
        plan,
        overrides,
        context_groups,
        computed_variables: computed_variables(&program),
        projection: JsProjection {
            root_type: program.root_type.to_string(),
            fields: fields(&program, schema, program.root_layout, program.root_class),
        },
    })
}

/// How many variables the planned operation declares
fn declared(parsed: &Parsed, name: Option<&str>) -> usize {
    let doc = parsed.doc();
    let op = doc.ops.iter().find(|op| name.is_none() || op.name == name);
    op.map_or(0, |op| doc.vars(op.vars).len())
}

/// Does a condition use a variable that isn't one of the first `declared`? The router's own
/// variables come after those: a `none_of` reads the client's, anything else is a name nobody
/// declared
fn reads_undeclared(program: &ExecutionProgram, declared: usize) -> bool {
    let mut after = program.vars.iter().skip(declared);
    after.any(|var| match &var.none_of {
        Some(atoms) => atoms.iter().any(|&(id, _)| id as usize >= declared),
        None => true,
    })
}

/// The plan as the addon gives it to JS. Serializes like the router's own plan, but every
/// fetch also has its `id` and `dependsOn`, and every batch fetch its `completes`, so JS can
/// start each fetch once the fetches it depends on are done. A fetch with context variables
/// also has its `maxContextGroups`, unless it has no limit. The router's own serialization
/// skips them, so the addon serializes the nodes holding fetches itself. It also has the
/// variables the router works out and the `projection` the router writes the response with,
/// both read off the router's program for the same plan.
pub struct JsQueryPlan {
    plan: QueryPlan,
    overrides: JsOverrides,
    /// Per fetch id - 1: the most context groups one request of it carries, `None` for no limit
    context_groups: Vec<Option<u32>>,
    computed_variables: BTreeMap<String, JsComputedVariable>,
    projection: JsProjection,
}

/// The progressive overrides the planner asked about. Only these decide which plan a request gets.
#[derive(Default, Serialize)]
struct JsOverrides {
    labels: Vec<String>,
    percentages: Vec<f64>,
}

impl JsOverrides {
    fn new<'a>(asked: impl Iterator<Item = &'a OverrideLabel>) -> Self {
        let mut overrides = Self::default();
        for label in asked {
            match label {
                OverrideLabel::Custom(label) => overrides.labels.push(label.clone()),
                OverrideLabel::Percentage(percentage) => overrides
                    .percentages
                    .push(*percentage as f64 / PERCENTAGE_SCALE_FACTOR as f64),
            }
        }
        overrides.labels.sort_unstable();
        overrides.percentages.sort_unstable_by(f64::total_cmp);
        // one label can be written in several ways, `percent(5)` and `percent(5.0)`
        overrides.labels.dedup();
        overrides.percentages.dedup();
        overrides
    }

    fn is_empty(&self) -> bool {
        self.labels.is_empty() && self.percentages.is_empty()
    }
}

impl Serialize for JsQueryPlan {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Plan<'a> {
            kind: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            node: Option<JsPlanNode<'a>>,
            #[serde(skip_serializing_if = "BTreeMap::is_empty")]
            computed_variables: &'a BTreeMap<String, JsComputedVariable>,
            projection: &'a JsProjection,
            #[serde(skip_serializing_if = "JsOverrides::is_empty")]
            overrides: &'a JsOverrides,
        }
        Plan {
            kind: self.plan.kind,
            node: self
                .plan
                .node()
                .map(|node| JsPlanNode(node, &self.context_groups)),
            computed_variables: &self.computed_variables,
            projection: &self.projection,
            overrides: &self.overrides,
        }
        .serialize(serializer)
    }
}

/// A Boolean variable the router works out from the client's: `true` unless every variable
/// of `notAll` has its value there
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JsComputedVariable {
    not_all: BTreeMap<String, bool>,
}

fn computed_variables(program: &ExecutionProgram) -> BTreeMap<String, JsComputedVariable> {
    program
        .vars
        .iter()
        .filter_map(|var| {
            let atoms = var.none_of.as_deref()?;
            let not_all = condition(program, atoms.iter().copied());
            Some((var.name.to_string(), JsComputedVariable { not_all }))
        })
        .collect()
}

/// (variable name, wanted value) of each (variable id, wanted value)
fn condition(
    program: &ExecutionProgram,
    atoms: impl Iterator<Item = (u16, bool)>,
) -> BTreeMap<String, bool> {
    atoms
        .map(|(var, want)| (program.vars[var as usize].name.to_string(), want))
        .collect()
}

/// The variable atoms of condition `cond`. Plans shown here are built without `@defer`, so
/// it has no block atoms.
fn condition_vars(program: &ExecutionProgram, cond: u32) -> impl Iterator<Item = (u16, bool)> + '_ {
    program.conds[cond as usize]
        .iter()
        .filter_map(|&atom| match atom {
            Atom::Var { id, want } => Some((id, want)),
            Atom::Deferred(_) => None,
        })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsProjection {
    root_type: String,
    fields: Vec<JsField>,
}

/// One place a response key is written in an object, see `ProjectionField` in
/// `query-plan.d.ts`
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsField {
    key: String,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<Vec<String>>,
    non_null: Vec<bool>,
    #[serde(rename = "if", skip_serializing_if = "Option::is_none")]
    condition: Option<BTreeMap<String, bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_types: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enum_values: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    selection: Option<JsSelection>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsSelection {
    #[serde(skip_serializing_if = "Option::is_none")]
    object_type: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    possible_types: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    abstract_type: Option<String>,
    fields: Vec<JsField>,
}

/// The fields of `layout`, an object stored in `class` (`NO_CLASS`: nothing brings it)
fn fields(program: &ExecutionProgram, schema: &Schema, layout: u32, class: u32) -> Vec<JsField> {
    let keys: &[Key] = match class {
        NO_CLASS => &[],
        class => &program.classes[class as usize].keys,
    };
    program.layouts[layout as usize]
        .entries
        .iter()
        .map(|e| {
            // a key's own cell is its position, the keys the planner aliased per type
            // (`key__Type`) come after every own key
            let stored = e.cell().and_then(|cell| keys.get(cell as usize));
            let from = (e.kind != EntryKind::Typename).then(|| {
                stored
                    .map(|own| {
                        keys.iter()
                            .filter(|k| k.cell == own.cell)
                            .map(|k| k.name().to_string())
                            .collect()
                    })
                    .unwrap_or_default()
            });
            let enum_values = match e.kind {
                EntryKind::Enum(id) => Some(
                    program.enums[id as usize]
                        .iter()
                        .map(|v| String::from_utf8_lossy(&v[1..v.len() - 1]).into_owned())
                        .collect(),
                ),
                _ => None,
            };
            let selection = match e.kind {
                EntryKind::Object(children) => selection(
                    program,
                    schema,
                    children,
                    stored.map_or(NO_CLASS, |k| k.child),
                ),
                _ => None,
            };
            JsField {
                key: e.response_key().to_string(),
                kind: match e.kind {
                    EntryKind::Typename => "typename",
                    EntryKind::Scalar | EntryKind::CustomScalar => "scalar",
                    EntryKind::Enum(_) => "enum",
                    EntryKind::Object(_) => "object",
                },
                from,
                non_null: (0..=e.list_depth).map(|l| e.non_null(l)).collect(),
                condition: e
                    .cond
                    .map(|c| condition(program, condition_vars(program, c.get()))),
                parent_types: e.type_guard.map(|guard| {
                    program.guards[guard.get() as usize]
                        .iter()
                        .map(|&t| schema.type_name(t).to_string())
                        .collect()
                }),
                enum_values,
                selection,
            }
        })
        .collect()
}

/// What an object field's value is written from, `None` when it's always `null`. Its type is
/// worked out like the router's writer does (`object_type`).
fn selection(
    program: &ExecutionProgram,
    schema: &Schema,
    child: u32,
    class: u32,
) -> Option<JsSelection> {
    let children = &program.children[child as usize];
    if children.ty == NONE {
        return None;
    }
    let types = schema.written_types(children.ty);
    let visible = |t: &&u32| !schema.ty(**t).hidden;
    let name = |t: &u32| schema.type_name(*t).to_string();
    let (object_type, possible_types, abstract_type) = match types {
        // an object type (or an interface only an interface object answers for): that one,
        // null when it's @inaccessible
        [only] if *only == children.ty => (visible(&only).then(|| name(only)), Vec::new(), None),
        // a union or interface, even with one member: the data's `__typename` has to name one
        // (an interface object subgraph names the interface itself)
        _ => (
            None,
            types.iter().filter(visible).map(name).collect(),
            (!types.is_empty() && !schema.ty(children.ty).hidden).then(|| name(&children.ty)),
        ),
    };
    Some(JsSelection {
        object_type,
        possible_types,
        abstract_type,
        fields: fields(program, schema, children.layout, class),
    })
}

struct JsPlanNode<'a>(&'a PlanNode, &'a [Option<u32>]);

struct JsPlanNodes<'a>(&'a [PlanNode], &'a [Option<u32>]);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsFetchNode<'a> {
    #[serde(flatten)]
    fetch: &'a FetchNode,
    id: FetchId,
    depends_on: &'a [FetchId],
    #[serde(skip_serializing_if = "Option::is_none")]
    max_context_groups: Option<u32>,
}

impl<'a> JsFetchNode<'a> {
    fn new(fetch: &'a FetchNode, context_groups: &[Option<u32>]) -> Self {
        let contextual = !FetchContext::variables(&fetch.context).is_empty();
        Self {
            fetch,
            id: fetch.id,
            depends_on: &fetch.depends_on,
            max_context_groups: max_context_groups(contextual, fetch.id, context_groups),
        }
    }
}

/// The most context groups one request of fetch `id` may carry, `None` for no limit
fn max_context_groups(contextual: bool, id: FetchId, groups: &[Option<u32>]) -> Option<u32> {
    let groups = groups
        .get((id.0 as usize).wrapping_sub(1))
        .copied()
        .flatten();
    groups.filter(|_| contextual)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsBatchFetchNode<'a> {
    #[serde(flatten)]
    batch: &'a BatchFetchNode,
    id: FetchId,
    depends_on: &'a [FetchId],
    completes: &'a [FetchId],
    #[serde(skip_serializing_if = "Option::is_none")]
    max_context_groups: Option<u32>,
}

#[derive(Serialize)]
struct JsDeferPrimary<'a> {
    subselection: &'a Option<String>,
    node: Option<JsPlanNode<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsDeferredNode<'a> {
    depends: &'a [DeferDependency],
    #[serde(skip_serializing_if = "Option::is_none")]
    label: &'a Option<String>,
    query_path: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    subselection: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    node: Option<JsPlanNode<'a>>,
}

// same shape as the router's `PlanNode`, only with ids on the fetches
#[derive(Serialize)]
#[serde(tag = "kind")]
enum JsTaggedPlanNode<'a> {
    Fetch(JsFetchNode<'a>),
    BatchFetch(JsBatchFetchNode<'a>),
    Sequence {
        nodes: JsPlanNodes<'a>,
    },
    Parallel {
        nodes: JsPlanNodes<'a>,
    },
    Flatten {
        path: &'a FlattenNodePath,
        node: JsPlanNode<'a>,
    },
    Subscription {
        primary: JsFetchNode<'a>,
    },
    Defer {
        primary: JsDeferPrimary<'a>,
        deferred: Vec<JsDeferredNode<'a>>,
    },
}

impl Serialize for JsPlanNode<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            PlanNode::Fetch(fetch) => JsTaggedPlanNode::Fetch(JsFetchNode::new(fetch, self.1)),
            PlanNode::BatchFetch(batch) => JsTaggedPlanNode::BatchFetch(JsBatchFetchNode {
                batch,
                id: batch.id,
                depends_on: &batch.depends_on,
                completes: &batch.completes,
                max_context_groups: max_context_groups(
                    batch
                        .entity_batch
                        .aliases
                        .iter()
                        .any(|alias| !FetchContext::variables(&alias.context).is_empty()),
                    batch.id,
                    self.1,
                ),
            }),
            PlanNode::Sequence(sequence) => JsTaggedPlanNode::Sequence {
                nodes: JsPlanNodes(&sequence.nodes, self.1),
            },
            PlanNode::Parallel(parallel) => JsTaggedPlanNode::Parallel {
                nodes: JsPlanNodes(&parallel.nodes, self.1),
            },
            PlanNode::Flatten(flatten) => JsTaggedPlanNode::Flatten {
                path: &flatten.path,
                node: JsPlanNode(&flatten.node, self.1),
            },
            PlanNode::Subscription(subscription) => JsTaggedPlanNode::Subscription {
                primary: JsFetchNode::new(&subscription.primary, self.1),
            },
            PlanNode::Defer(defer) => JsTaggedPlanNode::Defer {
                primary: JsDeferPrimary {
                    subselection: &defer.primary.subselection,
                    node: defer.primary.node.as_deref().map(|n| JsPlanNode(n, self.1)),
                },
                deferred: defer
                    .deferred
                    .iter()
                    .map(|deferred| JsDeferredNode {
                        depends: &deferred.depends,
                        label: &deferred.label,
                        query_path: &deferred.query_path,
                        subselection: &deferred.subselection,
                        node: deferred.node.as_deref().map(|n| JsPlanNode(n, self.1)),
                    })
                    .collect(),
            },
        }
        .serialize(serializer)
    }
}

impl Serialize for JsPlanNodes<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|n| JsPlanNode(n, self.1)))
    }
}

pub struct QueryPlanTask<'a> {
    pub planner: &'a Planner,
    pub query: String,
    pub operation_name: Option<String>,
    pub active_labels: HashSet<String>,
    pub percentage_value: f64,
    pub cancellation_token: Arc<CancellationToken>,
}

impl<'a> Task for QueryPlanTask<'a> {
    type Output = JsQueryPlan;
    type JsValue = Unknown<'a>;

    fn compute(&mut self) -> Result<Self::Output, napi::Error> {
        Ok(query_plan(
            self.planner,
            &self.query,
            self.operation_name.as_deref(),
            std::mem::take(&mut self.active_labels),
            self.percentage_value,
            &self.cancellation_token,
        )?)
    }

    fn resolve(
        &mut self,
        env: napi::Env,
        output: Self::Output,
    ) -> Result<Self::JsValue, napi::Error> {
        env.to_js_value(&output)
    }
}
