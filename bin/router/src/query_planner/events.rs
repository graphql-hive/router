use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use graphql_tools::static_graphql::schema::{Definition, InputValue, Value};

use super::{
    connectors::{
        argument, directive_imports, list_or_single,
        mapping::{output_items, OutputShape, Selection, StringTemplate},
        ConnectVersion, ConnectorDefinitions,
    },
    state::supergraph_state::{SchemaDocument, SupergraphState},
};

const EVENTS_SPEC: &str = "https://specs.graphql-hive.com/events/v0.1";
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
    pub(super) fn load(
        document: &SchemaDocument,
        original: &mut Option<SupergraphState>,
        connectors: Option<&ConnectorDefinitions>,
    ) -> Result<Self, String> {
        let mut events = Self::default();
        let Some(link) = document.definitions.iter().find_map(|def| {
            let Definition::SchemaDefinition(schema) = def else { return None };
            schema.directives.iter().find(|d| {
                d.name == "link" && matches!(argument(&d.arguments, "url"), Some(Value::String(url)) if url == EVENTS_SPEC)
            })
        }) else { return Ok(events) };
        let [alias] = directive_imports(&link.arguments, ["@subscribe"])?;
        let name = alias.unwrap_or_else(|| match argument(&link.arguments, "as") {
            Some(Value::String(namespace)) => format!("{namespace}__subscribe"),
            _ => "events__subscribe".into(),
        });
        let Some(root) = document.subscription_type() else {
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
                return Err(fail("@subscribe needs exactly one owning subgraph"));
            };
            let graph = &state.subgraph_names[*owner as usize];
            if connectors.is_some_and(|defs| defs.graphs.values().any(|def| &def.subgraph == graph))
            {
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
                        if template
                            .expressions()
                            .filter(|expr| {
                                matches!(expr.output_shape(), OutputShape::Array(_))
                                    || expr
                                        .direct_argument()
                                        .and_then(|name| definition.argument_types.get(name))
                                        .is_some_and(|ty| ty.is_list())
                            })
                            .nth(1)
                            .is_some()
                        {
                            return Err(fail("multiple lists in channel template"));
                        }
                        Ok(template)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
            let Some(Value::String(source)) = argument(args, "selection") else {
                return Err(fail("missing selection"));
            };
            let selection =
                Selection::parse(source, GRAMMAR).map_err(|err| fail(&err.to_string()))?;
            let ty = definition.field_type.inner_type();
            if source.trim() != "$" {
                if let Some(output) = state
                    .definitions
                    .get(ty)
                    .filter(|ty| ty.is_composite_type())
                {
                    let shape = selection.output_shape();
                    let mut items = Vec::new();
                    output_items(&shape, &mut items);
                    for field in output
                        .fields()
                        .values()
                        .filter(|f| f.resolvable_in.contains(owner))
                    {
                        if !items.iter().any(|item| {
                            let OutputShape::Object(fields) = item else {
                                return false;
                            };
                            fields
                                .get(&field.name)
                                .is_some_and(|s| *s != OutputShape::Missing)
                        }) {
                            return Err(fail(&format!(
                                "selection cannot produce {ty}.{}",
                                field.name
                            )));
                        }
                    }
                }
            }
            let context_keys = channels
                .iter()
                .flat_map(StringTemplate::expressions)
                .chain([&selection])
                .flat_map(Selection::variable_paths)
                .filter(|path| path.variable == "context")
                .filter_map(|path| path.path.into_iter().next())
                .collect();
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
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_planner::{
        connectors::mapping::Variables,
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
            .replace("@subscribe", "@x")
            .replace(r#"["@x"]"#, r#"[{name: "@subscribe", as: "@x"}]"#)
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
        let unlinked = sdl.replace("/events/v0.1", "/other/v0.1");
        let planner =
            Planner::new_from_supergraph(&parse_schema(&unlinked), Default::default()).unwrap();
        assert!(planner.events.graphs.is_empty());
    }

    #[test]
    fn channels_skip_null_and_fan_out_one_list() {
        let vars = Variables::from([
            ("args".into(), json!({"ids": [1, null, 2], "empty": null})),
            ("context".into(), json!({"userId": "u"})),
        ]);
        let render = |source| {
            StringTemplate::parse(source, GRAMMAR)
                .unwrap()
                .render_channels(&vars)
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
