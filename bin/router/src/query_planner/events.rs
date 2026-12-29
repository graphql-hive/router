use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use graphql_tools::{
    ast::TypeDefinitionFields,
    static_graphql::schema::{Definition, InputValue, Value},
};

use super::{
    connectors::{
        argument, directive_imports, list_or_single,
        mapping::{output_items, OutputShape, Selection, StringTemplate},
        ConnectVersion, ConnectorDefinitions,
    },
    state::supergraph_state::{SchemaDocument, SubgraphName, SupergraphField, SupergraphState},
};

const EVENTS_SPEC: &str = "https://specs.graphql-hive.com/events/";
const GRAMMAR: ConnectVersion = ConnectVersion::V0_4;

#[derive(Debug, Default)]
pub(crate) struct EventDefinitions {
    pub graphs: HashMap<String, HashMap<String, Arc<EventField>>>,
}

#[derive(Debug)]
pub(crate) struct EventField {
    pub provider: String,
    pub channels: Vec<StringTemplate>,
    pub format: EventFormat,
    pub selection: Selection,
    pub arguments: Vec<InputValue>,
    pub context_keys: HashSet<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EventFormat {
    Json,
    Msgpack,
}

impl EventDefinitions {
    pub(super) fn event_stream_directive_name(
        document: &SchemaDocument,
    ) -> Result<Option<String>, String> {
        let mut link = None;
        for def in &document.definitions {
            let Definition::SchemaDefinition(schema) = def else {
                continue;
            };
            for directive in schema.directives.iter().filter(|dir| dir.name == "link") {
                let Some(Value::String(url)) = argument(&directive.arguments, "url") else {
                    continue;
                };
                match url.strip_prefix(EVENTS_SPEC) {
                    Some("v0.1") => link = Some(directive),
                    Some(_) => return Err("unsupported events version".into()),
                    None => continue,
                }
            }
        }
        let Some(link) = link else { return Ok(None) };
        let [alias] = directive_imports(&link.arguments, ["@eventStream"])?;
        let name = alias.unwrap_or_else(|| match argument(&link.arguments, "as") {
            Some(Value::String(namespace)) => format!("{namespace}__eventStream"),
            _ => "events__eventStream".into(),
        });
        Ok(Some(name))
    }

    pub(super) fn load(
        document: &SchemaDocument,
        original: &mut Option<SupergraphState>,
        connectors: Option<&ConnectorDefinitions>,
    ) -> Result<Self, String> {
        let mut events = Self::default();
        let Some(name) = Self::event_stream_directive_name(document)? else {
            return Ok(events);
        };
        let root = document.subscription_type();
        validate_locations(document, &name, root.map(|ty| ty.name.as_str()))?;
        let Some(root) = root else {
            return Ok(events);
        };
        let state = original.get_or_insert_with(|| SupergraphState::new(document));
        for field in &root.fields {
            let Some(directive) = field.directives.iter().find(|d| d.name == name) else {
                continue;
            };
            let fail = |reason: &str| format!("{}.{}: {reason}", root.name, field.name);
            let definition = state
                .definitions
                .get(&root.name)
                .and_then(|root| root.fields().get(&field.name))
                .ok_or_else(|| fail("missing subscription field"))?;
            let [owner] = definition.resolvable_in.as_ref() else {
                return Err(fail("@eventStream needs exactly one owning subgraph"));
            };
            let graph = &state.subgraph_names[*owner as usize];
            let graph_id = &state
                .subgraph_state(&SubgraphName(graph.clone()))
                .map_err(|err| fail(&err.to_string()))?
                .graph_id;
            if connectors.is_some_and(|defs| defs.graphs.contains_key(graph_id)) {
                return Err(fail(&format!(
                    "event subgraph '{graph}' cannot link the connect spec"
                )));
            }
            let args = &directive.arguments;
            let Some(Value::String(provider)) = argument(args, "provider") else {
                return Err(fail("expected a provider name"));
            };
            let format = match argument(args, "format") {
                None => EventFormat::Json,
                Some(Value::Enum(value)) if value == "JSON" => EventFormat::Json,
                Some(Value::Enum(value)) if value == "MSGPACK" => EventFormat::Msgpack,
                _ => return Err(fail("expected JSON or MSGPACK")),
            };
            let channels =
                list_or_single(argument(args, "channels").ok_or_else(|| fail("missing channels"))?)
                    .iter()
                    .map(|channel| {
                        let Value::String(template) = channel else {
                            return Err(fail("expected a channel template"));
                        };
                        let template = StringTemplate::parse(template, GRAMMAR)
                            .map_err(|err| fail(&err.to_string()))?;
                        let mut has_list = false;
                        for expr in template.expressions() {
                            let shape =
                                expr.output_shape().map_err(|err| fail(&err.to_string()))?;
                            if matches!(shape, OutputShape::Array(_))
                                || expr
                                    .direct_argument()
                                    .and_then(|name| definition.argument_types.get(name))
                                    .is_some_and(|ty| ty.is_list())
                            {
                                if has_list {
                                    return Err(fail("multiple lists in channel template"));
                                }
                                has_list = true;
                            }
                        }
                        Ok(template)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
            if channels.is_empty() {
                return Err(fail("expected at least one channel"));
            }
            let Some(Value::String(source)) = argument(args, "selection") else {
                return Err(fail("missing selection"));
            };
            let selection =
                Selection::parse(source, GRAMMAR).map_err(|err| fail(&err.to_string()))?;
            let shape = selection
                .output_shape()
                .map_err(|err| fail(&err.to_string()))?;
            validate_selection(state, *owner, graph_id, definition, &[&shape])
                .map_err(|reason| fail(&reason))?;
            let mut context_keys = HashSet::new();
            for read in channels
                .iter()
                .flat_map(StringTemplate::expressions)
                .flat_map(|expr| expr.event_variable_paths(true))
                .chain(selection.event_variable_paths(false))
            {
                match read.variable.as_str() {
                    "context" => {
                        let key = read
                            .path
                            .into_iter()
                            .next()
                            .ok_or_else(|| fail("$context requires a statically named key"))?;
                        context_keys.insert(key);
                    }
                    "args" => {
                        if let Some(arg) = read
                            .path
                            .first()
                            .filter(|name| !definition.argument_types.contains_key(*name))
                        {
                            return Err(fail(&format!("unknown argument $args.{arg}")));
                        }
                    }
                    "" => return Err(fail("$ is not available in channel templates")),
                    name => return Err(fail(&format!("unknown variable ${name}"))),
                }
            }
            events.graphs.entry(graph.clone()).or_default().insert(
                field.name.clone(),
                Arc::new(EventField {
                    provider: provider.clone(),
                    channels,
                    format,
                    selection,
                    arguments: field.arguments.clone(),
                    context_keys,
                }),
            );
        }
        if events.graphs.is_empty() {
            return Ok(events);
        }
        for ty in [&state.query_type, &root.name]
            .into_iter()
            .chain(state.mutation_type.iter())
        {
            let Some(output) = state.definitions.get(ty) else {
                continue;
            };
            for field in output.fields().values() {
                for &owner in field.resolvable_in.iter() {
                    let graph = &state.subgraph_names[owner as usize];
                    let Some(fields) = events.graphs.get(graph) else {
                        continue;
                    };
                    if ty != &root.name {
                        return Err(format!(
                            "{ty}.{}: event subgraph '{graph}' cannot resolve this field",
                            field.name
                        ));
                    }
                    if !fields.contains_key(&field.name) {
                        return Err(format!(
                            "{ty}.{}: event subgraph '{graph}' requires @{name}",
                            field.name
                        ));
                    }
                }
            }
        }
        for (ty, definition) in &state.definitions {
            for join in definition.join_types() {
                if join.resolvable && join.key.is_some() {
                    if let Some(graph) = state
                        .known_subgraphs
                        .get(&join.graph_id)
                        .filter(|graph| events.graphs.contains_key(*graph))
                    {
                        return Err(format!(
                            "{ty}: event subgraph '{graph}' cannot resolve entity keys"
                        ));
                    }
                }
            }
        }
        Ok(events)
    }
}

fn matches_list_depth(shape: &OutputShape, depth: usize) -> bool {
    match shape {
        // subselections map over arrays of any depth when the input shape is unknown
        OutputShape::Unknown
        | OutputShape::Null
        | OutputShape::Missing
        | OutputShape::Object(_) => true,
        OutputShape::OneOf(items) => items.iter().all(|item| matches_list_depth(item, depth)),
        OutputShape::Array(item) if matches!(item.as_ref(), OutputShape::Object(_)) => depth == 1,
        OutputShape::Array(item) => depth > 0 && matches_list_depth(item, depth - 1),
        _ => depth == 0,
    }
}

fn validate_selection(
    state: &SupergraphState,
    owner: u16,
    graph_id: &str,
    field: &SupergraphField,
    shapes: &[&OutputShape],
) -> Result<(), String> {
    let depth = field.field_type.list_depth();
    if !shapes.iter().all(|shape| matches_list_depth(shape, depth)) {
        return Err(format!(
            "selection for {} must have list depth {depth}",
            field.name
        ));
    }
    let ty = field.inner_type_in(Some(graph_id));
    let Some(types) = state.possible_types_in_subgraph(ty, graph_id) else {
        return Ok(());
    };
    let mut items = Vec::new();
    for shape in shapes {
        output_items(shape, &mut items);
    }
    for item in &items {
        let OutputShape::Object(fields) = item else {
            continue;
        };
        let Some(typename) = fields.get("__typename") else {
            if !types.contains(ty) {
                return Err(format!("selection must map {ty}.__typename"));
            }
            continue;
        };
        let alternatives = match typename {
            OutputShape::OneOf(items) => items.as_slice(),
            other => std::slice::from_ref(other),
        };
        for value in alternatives {
            match value {
                OutputShape::StringLiteral(member) => {
                    if !types.contains(member)
                        || state.possible_types_in_subgraph(member, graph_id).is_none()
                    {
                        return Err(format!(
                            "{member} is not a member of {ty} in the event subgraph"
                        ));
                    }
                }
                OutputShape::Text | OutputShape::Unknown => {}
                _ => return Err(format!("selection must map {ty}.__typename to a string")),
            }
        }
    }
    // a passthrough like $ or instrument: $.instrument has no known child fields
    if items.contains(&&OutputShape::Unknown) {
        return Ok(());
    }
    for member in types
        .iter()
        .map(String::as_str)
        .chain(types.is_empty().then_some(ty))
    {
        let Some(output) = state.definitions.get(member) else {
            continue;
        };
        let objects = items
            .iter()
            .filter_map(|shape| {
                let OutputShape::Object(fields) = shape else {
                    return None;
                };
                match fields.get("__typename") {
                    Some(OutputShape::StringLiteral(name)) if name != member => None,
                    _ => Some(fields),
                }
            })
            .collect::<Vec<_>>();
        for field in output
            .fields()
            .values()
            .filter(|f| f.resolvable_in.contains(&owner))
        {
            let children = objects
                .iter()
                .filter_map(|fields| fields.get(&field.name))
                .filter(|shape| **shape != OutputShape::Missing)
                .collect::<Vec<_>>();
            if children.is_empty() {
                return Err(format!("selection cannot produce {member}.{}", field.name));
            }
            validate_selection(state, owner, graph_id, field, &children)?;
        }
    }
    Ok(())
}

fn validate_locations(
    document: &SchemaDocument,
    name: &str,
    root: Option<&str>,
) -> Result<(), String> {
    for def in &document.definitions {
        let (Some(ty), Some(TypeDefinitionFields::Fields(fields))) = (def.name(), def.fields())
        else {
            continue;
        };
        if Some(ty) == root {
            continue;
        }
        for field in fields {
            if field.directives.iter().any(|dir| dir.name == name) {
                return Err(format!(
                    "{ty}.{}: @{name} is only allowed on subscription root fields",
                    field.name
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_planner::{
        connectors::mapping::{test_values::variables, TemplateExt},
        planner::Planner,
        tests::testkit::{build_query_plan_with_defaults, init_logger, read_supergraph},
        utils::parsing::{parse_operation, parse_schema},
    };
    use serde_json::json;

    const EVENTS: &str = "src/query_planner/tests/fixtures/events/supergraph.graphql";

    #[test]
    fn loads_imports_and_single_owner() {
        let original = read_supergraph(EVENTS);
        let aliased = original
            .replace("@eventStream", "@x")
            .replace(r#"["@x"]"#, r#"[{name: "@eventStream", as: "@x"}]"#)
            .replace(
                "quote(instrumentId: ID!): Quote",
                "quote(instrumentId: ID!): Quote @join__field(graph: EVENTS)",
            );
        for sdl in [&original, &aliased] {
            let planner =
                Planner::new_from_supergraph(&parse_schema(sdl), Default::default()).unwrap();
            let fields = &planner.events.graphs["events"];
            assert_eq!(fields["quote"].format, EventFormat::Msgpack);
            assert!(fields["quote"].context_keys.contains("userId"));
            assert_eq!(fields["updates"].format, EventFormat::Json);
        }
    }

    #[test]
    fn rejects_a_connect_link_on_an_event_subgraph_without_connectors() {
        let sdl = read_supergraph(EVENTS).replace(
            "schema\n",
            "schema\n  @join__directive(graphs: [EVENTS], name: \"link\", args: {url: \"https://specs.apollo.dev/connect/v0.4\"})\n",
        );
        let error = Planner::new_from_supergraph(&parse_schema(&sdl), Default::default())
            .err()
            .unwrap();
        insta::assert_snapshot!(error, @"failed to build plan: Internal Error: invalid events declaration: Subscription.quote: event subgraph 'events' cannot link the connect spec");
    }

    #[test]
    fn rejects_event_stream_outside_the_subscription_root() {
        let sdl = read_supergraph(EVENTS)
            .replace("@eventStream", "@x")
            .replace(r#"["@x"]"#, r#"[{name: "@eventStream", as: "@x"}]"#);
        for (target, coordinate) in [
            ("price: String", "Quote.price"),
            ("quote(id: ID!): Quote", "Query.quote"),
        ] {
            let sdl = sdl.replace(target, &format!("{target} @x"));
            let error = Planner::new_from_supergraph(&parse_schema(&sdl), Default::default())
                .err()
                .unwrap();
            assert_eq!(error.to_string(), format!("failed to build plan: Internal Error: invalid events declaration: {coordinate}: @x is only allowed on subscription root fields"));
        }
    }

    #[test]
    fn rejects_query_or_mutation_fields_resolved_by_an_event_subgraph() {
        let sdl = read_supergraph(EVENTS);
        let query = sdl.replace(
            "quote(id: ID!): Quote @join__field(graph: MAIN)",
            "quote(id: ID!): Quote @join__field(graph: EVENTS)",
        );
        let mutation = sdl.replace("query: Query", "query: Query mutation: Mutation")
            + "\ntype Mutation @join__type(graph: EVENTS) { publish: Boolean }";
        let shared = query.replace(
            "quote(id: ID!): Quote",
            "quote(id: ID!): Quote @join__field(graph: MAIN)",
        );
        for (sdl, coordinate) in [
            (query, "Query.quote"),
            (shared, "Query.quote"),
            (mutation, "Mutation.publish"),
        ] {
            let error = Planner::new_from_supergraph(&parse_schema(&sdl), Default::default())
                .err()
                .unwrap();
            assert_eq!(error.to_string(), format!("failed to build plan: Internal Error: invalid events declaration: {coordinate}: event subgraph 'events' cannot resolve this field"));
        }
    }

    #[test]
    fn rejects_non_event_subscriptions_and_resolvable_keys_on_event_graphs() {
        let sdl = read_supergraph(EVENTS);
        let invalid = sdl.replace("updates(ids:", "other: String updates(ids:");
        let error = Planner::new_from_supergraph(&parse_schema(&invalid), Default::default())
            .err()
            .unwrap();
        insta::assert_snapshot!(error, @"failed to build plan: Internal Error: invalid events declaration: Subscription.other: event subgraph 'events' requires @eventStream");
        for key in ["", ", resolvable: true"] {
            let invalid = sdl.replace(", resolvable: false", key);
            let error = Planner::new_from_supergraph(&parse_schema(&invalid), Default::default())
                .err()
                .unwrap();
            assert_eq!(error.to_string(), "failed to build plan: Internal Error: invalid events declaration: Quote: event subgraph 'events' cannot resolve entity keys");
        }
    }

    #[test]
    fn rejects_empty_channels_and_unknown_event_inputs() {
        let sdl = read_supergraph(EVENTS);
        let rejects = |schema: String, reason: &str| {
            let error = Planner::new_from_supergraph(&parse_schema(&schema), Default::default())
                .err()
                .unwrap();
            assert!(error.to_string().contains(reason), "{error}");
        };
        rejects(
            sdl.replace(r#"["quote:{$args.ids}"]"#, "[]"),
            "at least one channel",
        );
        for read in ["$", "$.id"] {
            rejects(sdl.replace("$args.ids", read), "$ is not available");
        }
        for (read, reason) in [
            ("$args.typo", "unknown argument $args.typo"),
            ("$env.secret", "unknown variable $env"),
            ("$typo", "unknown variable $typo"),
        ] {
            rejects(sdl.replace("$args.ids", read), reason);
            rejects(
                sdl.replace("id price", &format!("id price: {read}")),
                reason,
            );
        }
    }

    #[test]
    fn rejects_whole_or_computed_context_reads_in_channels_and_selections() {
        let sdl = read_supergraph(EVENTS);
        for read in ["$context", "$context->get($args.instrumentId)"] {
            for invalid in [
                sdl.replace("$context.userId", read),
                sdl.replace("id price", &format!("id price: {read}")),
            ] {
                let error =
                    Planner::new_from_supergraph(&parse_schema(&invalid), Default::default())
                        .err()
                        .unwrap();
                assert_eq!(error.to_string(), "failed to build plan: Internal Error: invalid events declaration: Subscription.quote: $context requires a statically named key");
            }
        }
        let literal = sdl.replace("$context.userId", "$context->get('userId')");
        let planner =
            Planner::new_from_supergraph(&parse_schema(&literal), Default::default()).unwrap();
        assert!(planner.events.graphs["events"]["quote"]
            .context_keys
            .contains("userId"));
    }

    #[test]
    fn validates_nested_event_fields_but_not_passthrough_objects() {
        let base = read_supergraph(EVENTS).replace(
            "price: String",
            "price: String instrument: Instrument @join__field(graph: EVENTS)",
        ) + r#"
            type Instrument @join__type(graph: EVENTS, key: "id", resolvable: false) @join__type(graph: MAIN, key: "id") {
              id: ID!
              ticker: String @join__field(graph: EVENTS)
              name: String @join__field(graph: MAIN)
            }
            "#;
        let load = |mapping: &str| {
            Planner::new_from_supergraph(
                &parse_schema(&base.replace("id price", &format!("id price {mapping}"))),
                Default::default(),
            )
        };
        let error = load("instrument { id }").err().unwrap();
        insta::assert_snapshot!(error, @"failed to build plan: Internal Error: invalid events declaration: Subscription.quote: selection cannot produce Instrument.ticker");
        load("instrument { id ticker }").unwrap();
        load("instrument: $.instrument").unwrap();
    }

    #[test]
    fn validates_static_list_depth_but_accepts_passthrough_shapes() {
        let base = read_supergraph(EVENTS);
        let load = |ty: &str, mapping: &str| {
            let sdl = base
                .replace(
                    "instrumentId: ID!): Quote",
                    &format!("instrumentId: ID!): {ty}"),
                )
                .replace("$.payload { id price }", mapping);
            Planner::new_from_supergraph(&parse_schema(&sdl), Default::default())
        };
        for (ty, mapping, field) in [
            ("Quote", "[{ id price }]", "quote"),
            ("[Quote!]!", "1", "quote"),
            ("[[Quote]]", "[{ id price }]", "quote"),
            ("Quote", "id price: [1]", "price"),
        ] {
            let error = load(ty, mapping).err().unwrap();
            assert!(
                error
                    .to_string()
                    .contains(&format!("selection for {field} must have list depth")),
                "{error}"
            );
        }
        load("[Quote!]!", "id price").unwrap();
        load("[Quote!]!", "$.payload { id price }").unwrap();
        load("[[Quote!]!]!", "[[{ id price }]]").unwrap();
        load("[Quote]", "$").unwrap();
        load("[Quote]", "$.payload").unwrap();

        let nested = base
            .replace(
                "price: String",
                "price: String bids: [Level!] @join__field(graph: EVENTS)",
            )
            .replace("id price", "id price bids { price size }")
            + "\ntype Level @join__type(graph: EVENTS) { price: String size: Int }";
        Planner::new_from_supergraph(&parse_schema(&nested), Default::default()).unwrap();
    }

    #[test]
    fn checks_concrete_selection_branches_for_unions_and_interfaces() {
        for (abstract_type, implementation) in [
            (
                r#"union Asset @join__type(graph: EVENTS) @join__unionMember(graph: EVENTS, member: "Stock") @join__unionMember(graph: EVENTS, member: "Bond") = Stock | Bond"#,
                "",
            ),
            (
                "interface Asset @join__type(graph: EVENTS) { id: ID! }",
                r#"implements Asset @join__implements(graph: EVENTS, interface: "Asset")"#,
            ),
        ] {
            let sdl = read_supergraph(EVENTS).replace("instrumentId: ID!): Quote", "instrumentId: ID!): Asset")
                .replace("$.payload { id price }", "$.kind->match(['stock', {__typename: 'Stock' id}], [@, {__typename: 'Bond' id ticker}])")
                + &format!(r#"
                    {abstract_type}
                    type Stock {implementation} @join__type(graph: EVENTS) {{ id: ID! ticker: String }}
                    type Bond {implementation} @join__type(graph: EVENTS) {{ id: ID! ticker: String }}
                "#);
            let error = Planner::new_from_supergraph(&parse_schema(&sdl), Default::default())
                .err()
                .unwrap();
            assert_eq!(error.to_string(), "failed to build plan: Internal Error: invalid events declaration: Subscription.quote: selection cannot produce Stock.ticker");
            let valid = sdl.replace("'Stock' id", "'Stock' id ticker");
            Planner::new_from_supergraph(&parse_schema(&valid), Default::default()).unwrap();
            let missing = valid.replace("__typename: 'Stock' ", "");
            let error = Planner::new_from_supergraph(&parse_schema(&missing), Default::default())
                .err()
                .unwrap();
            assert_eq!(error.to_string(), "failed to build plan: Internal Error: invalid events declaration: Subscription.quote: selection must map Asset.__typename");
            for value in ["1", "true", "['Stock']"] {
                let invalid = valid.replace("'Stock'", value);
                let error =
                    Planner::new_from_supergraph(&parse_schema(&invalid), Default::default())
                        .err()
                        .unwrap();
                assert_eq!(error.to_string(), "failed to build plan: Internal Error: invalid events declaration: Subscription.quote: selection must map Asset.__typename to a string");
            }
            for value in [
                "'Stok'",
                "$.type ?? 'Stok'",
                "$.kind->match(['stock', 'Stock'], [@, 'Stok'])",
            ] {
                let invalid = valid.replace("'Stock'", value);
                let error =
                    Planner::new_from_supergraph(&parse_schema(&invalid), Default::default())
                        .err()
                        .unwrap();
                assert_eq!(error.to_string(), "failed to build plan: Internal Error: invalid events declaration: Subscription.quote: Stok is not a member of Asset in the event subgraph");
            }
            let dynamic = valid.replace("'Stock'", "$.type");
            Planner::new_from_supergraph(&parse_schema(&dynamic), Default::default()).unwrap();
        }
    }

    #[test]
    fn rejects_incomplete_selection_and_invalid_template() {
        let sdl = read_supergraph(EVENTS);
        for (old, new, reason) in [
            ("id price", "id", "Quote.price"),
            ("{$args.ids}", "{$args.ids", "unterminated"),
            ("{$args.ids}", "{$args.ids}:{$args.ids}", "multiple lists"),
        ] {
            let error = Planner::new_from_supergraph(
                &parse_schema(&sdl.replace(old, new)),
                Default::default(),
            )
            .err()
            .unwrap();
            assert!(error.to_string().contains(reason), "{error}");
        }
    }

    #[test]
    fn rejects_unsupported_events_versions_but_ignores_other_specs() {
        let sdl = read_supergraph(EVENTS);
        let unsupported = sdl.replace("/events/v0.1", "/events/v0.2");
        let error = Planner::new_from_supergraph(&parse_schema(&unsupported), Default::default())
            .err()
            .unwrap();
        insta::assert_snapshot!(error, @"failed to build plan: Internal Error: invalid events declaration: unsupported events version");
        let unlinked = sdl.replace("/events/", "/other/");
        let planner =
            Planner::new_from_supergraph(&parse_schema(&unlinked), Default::default()).unwrap();
        assert!(planner.events.graphs.is_empty());
    }

    #[test]
    fn channels_skip_null_and_fan_out_one_list() {
        let vars = variables([
            ("args", json!({"ids": [1, null, 2], "empty": null})),
            ("context", json!({"userId": "u"})),
        ]);
        let render = |source| {
            let mut channels = Default::default();
            StringTemplate::parse(source, GRAMMAR)
                .unwrap()
                .render_channels(&vars, &mut channels)
                .map(|_| Vec::from_iter(channels))
        };
        assert_eq!(
            render("{$context.userId}:{$args.ids}:x").unwrap(),
            ["u:1:x", "u:2:x"]
        );
        assert!(render("x:{$args.empty}").unwrap().is_empty());
        assert!(render("x:{$context.missing}").unwrap().is_empty());
        assert!(render("{$args.ids}:{$args.ids}").is_err());
    }

    #[test]
    fn limits_distinct_channels_across_templates_while_rendering() {
        use crate::query_planner::connectors::mapping::ChannelError;
        let mut channels = Default::default();
        let template = StringTemplate::parse("{$args.ids}", GRAMMAR).unwrap();
        let vars = variables([("args", json!({"ids": (0..100).collect::<Vec<_>>()}))]);
        template.render_channels(&vars, &mut channels).unwrap();
        template.render_channels(&vars, &mut channels).unwrap();
        assert_eq!(channels.len(), 100);
        let extra = StringTemplate::parse("extra:{$args.ids}", GRAMMAR).unwrap();
        assert_eq!(
            extra.render_channels(&vars, &mut channels),
            Err(ChannelError::TooMany)
        );
        assert_eq!(channels.len(), 101);
    }

    #[test]
    fn resolves_main_only_fields_per_event() -> Result<(), Box<dyn std::error::Error>> {
        init_logger();
        let document = parse_operation("subscription { quote(instrumentId: 1) { price name } }");
        let plan = build_query_plan_with_defaults(EVENTS, document)?;
        insta::assert_snapshot!(format!("{plan}"), @r#"
        QueryPlan {
          Sequence {
            Subscription {
              Fetch(service: "events") {
                subscription {
                  quote(instrumentId: 1) {
                    __typename
                    price
                    id
                  }
                }
              },
            },
            Flatten(path: "quote") {
              Fetch(service: "main") {
                {
                  ... on Quote {
                    __typename
                    id
                  }
                } =>
                {
                  ... on Quote {
                    name
                  }
                }
              },
            },
          },
        },
        "#);
        Ok(())
    }
}
