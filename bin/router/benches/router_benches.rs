use std::{collections::HashSet, hint::black_box, sync::Arc};

use criterion::{criterion_group, criterion_main, Criterion};
use hive_router::executor::execution::{
    client_request_details::JwtRequestDetails, plan::CoerceVariablesPayload,
};
use hive_router::executor::introspection::schema::SchemaWithMetadata;
use hive_router::executor::variables::VariableDefinition;
use hive_router::pipeline::authorization::{filter_unauthorized, metadata::AuthorizationMetadata};
use hive_router::pipeline::normalize::{GraphQLNormalizationPayload, OperationIdentity};
use hive_router::query_planner::{
    consumer_schema::ConsumerSchema,
    planner::doc::Parsed,
    state::supergraph_state::{OperationKind, SupergraphState},
};

/// Each case: its name, the scopes of an authenticated user (`None`: not authenticated) and the
/// operation
type Case = (&'static str, Option<&'static [&'static str]>, &'static str);

fn authorization_benchmark(c: &mut Criterion) {
    let supergraph_document = hive_router::sdl::parse(get_supergraph_sdl()).unwrap();
    let supergraph_state = SupergraphState::new(&supergraph_document);
    let consumer_schema = ConsumerSchema::new(get_supergraph_sdl(), false).unwrap();
    let metadata = consumer_schema.schema_metadata();
    let authorization = AuthorizationMetadata::build(&supergraph_state, &metadata).unwrap();
    let variables = CoerceVariablesPayload {
        variables_map: None,
    };
    let granted_policies = HashSet::new();

    let cases: &[Case] = &[
        (
            "bubble",
            None,
            "query { topProducts(first: 1) { name price } }",
        ),
        (
            "complex unauth",
            None,
            "query { topProducts { name shippingEstimate reviews { body } } me { name birthday } }",
        ),
        (
            "complex partially unauth",
            Some(&["read:shipping"]),
            "query { topProducts { name shippingEstimate reviews { body } } me { name birthday } }",
        ),
        (
            "large mostly authorized",
            Some(&["read:price", "read:shipping", "read:birthday"]),
            r#"query {
            topProducts(first: 20) {
                upc
                weight
                name
                price
                inStock
                shippingEstimate
                notes
                internal
                reviews {
                    id
                    body
                    author {
                        id
                        name
                        username
                        birthday
                    }
                }
            }
            users {
                id
                name
                username
                birthday
                reviews {
                    id
                    body
                }
            }
            me {
                id
                name
                username
                birthday
                reviews {
                    id
                    body
                }
            }
        }"#,
        ),
        (
            "large partially denied",
            Some(&[]),
            r#"query {
            topProducts(first: 20) {
                upc
                weight
                name
                price
                inStock
                shippingEstimate
                notes
                internal
                reviews {
                    id
                    body
                    author {
                        id
                        name
                        username
                        birthday
                    }
                }
            }
            me {
                id
                name
                username
                birthday
                reviews {
                    id
                    body
                }
            }
        }"#,
        ),
        (
            "deep nested scattered",
            Some(&["read:price", "read:shipping"]),
            r#"query {
            topProducts(first: 10) {
                upc
                name
                price
                weight
                inStock
                shippingEstimate
                notes
                internal
                reviews {
                    id
                    body
                    author {
                        id
                        name
                        username
                        birthday
                        reviews {
                            id
                            body
                            product {
                                upc
                                name
                                price
                                weight
                                notes
                                internal
                                reviews {
                                    id
                                    body
                                }
                            }
                        }
                    }
                    product {
                        upc
                        name
                        price
                        shippingEstimate
                    }
                }
            }
        }"#,
        ),
        (
            "large unauthenticated",
            None,
            r#"query {
            topProducts(first: 20) {
                upc
                weight
                name
                price
                inStock
                shippingEstimate
                notes
                internal
                reviews {
                    id
                    body
                    author {
                        id
                        name
                        username
                    }
                }
            }
            me {
                id
                name
            }
        }"#,
        ),
        (
            "interface auth inline fragments unauth",
            None,
            r#"query {
            me {
                name
                socialAccounts {
                    url
                    handle
                    ... on TwitterAccount {
                        followers
                    }
                    ... on GitHubAccount {
                        repoCount
                    }
                }
            }
        }"#,
        ),
        (
            "interface auth inline fragments auth",
            Some(&[]),
            r#"query {
            me {
                name
                socialAccounts {
                    url
                    handle
                    ... on TwitterAccount {
                        followers
                    }
                    ... on GitHubAccount {
                        repoCount
                    }
                }
            }
        }"#,
        ),
    ];

    for &(name, scopes, query) in cases {
        let payload = normalize(query);
        let jwt = match scopes {
            None => JwtRequestDetails::Unauthenticated,
            Some(scopes) => JwtRequestDetails::Authenticated {
                token: "123".into(),
                prefix: Some("Bearer".into()),
                claims: sonic_rs::Value::new(),
                scopes: Some(scopes.iter().map(|scope| scope.to_string()).collect()),
            },
        };
        c.bench_function(name, |b| {
            b.iter(|| {
                black_box(
                    filter_unauthorized(
                        &payload,
                        &authorization,
                        &metadata,
                        &variables,
                        &jwt,
                        &granted_policies,
                        true,
                    )
                    .unwrap(),
                );
            })
        });
    }
}

/// What normalization gives for a query without variables, the only kind these cases have
fn normalize(query: &str) -> GraphQLNormalizationPayload {
    let parsed = Arc::new(Parsed::new(query.into()).unwrap());
    GraphQLNormalizationPayload {
        operation_name: None,
        operation_kind: OperationKind::Query,
        root_type_name: "Query".to_string(),
        normalized_operation_hash: 0,
        operation_identity: OperationIdentity {
            name: None,
            operation_type: OperationKind::Query,
            client_document_hash: String::new(),
        },
        variable_definitions: VariableDefinition::of_doc(parsed.doc(), None).into(),
        may_defer: false,
        has_unconditional_defer: false,
        has_introspection: false,
        introspects: false,
        rewritten_document: None,
        extracted_arguments: Default::default(),
        parsed,
    }
}

criterion_group!(benches, authorization_benchmark);
criterion_main!(benches);

fn get_supergraph_sdl<'a>() -> &'a str {
    r#"
    schema
      @link(url: "https://specs.apollo.dev/link/v1.0")
      @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
      @link(url: "https://specs.apollo.dev/requiresScopes/v0.1", for: SECURITY)
      @link(url: "https://specs.apollo.dev/authenticated/v0.1", for: SECURITY) {
      query: Query
    }

    directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

    directive @requiresScopes(
      scopes: [[requiresScopes__Scope!]!]!
    ) on FIELD_DEFINITION | OBJECT | INTERFACE | SCALAR | ENUM
    directive @authenticated on FIELD_DEFINITION | OBJECT | INTERFACE | SCALAR | ENUM

    scalar requiresScopes__Scope

    directive @join__field(
      graph: join__Graph
      requires: join__FieldSet
      provides: join__FieldSet
      type: String
      external: Boolean
      override: String
      usedOverridden: Boolean
    ) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

    directive @join__graph(name: String!, url: String!) on ENUM_VALUE

    directive @join__implements(
      graph: join__Graph!
      interface: String!
    ) repeatable on OBJECT | INTERFACE

    directive @join__type(
      graph: join__Graph!
      key: join__FieldSet
      extension: Boolean! = false
      resolvable: Boolean! = true
      isInterfaceObject: Boolean! = false
    ) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

    directive @join__unionMember(
      graph: join__Graph!
      member: String!
    ) repeatable on UNION

    directive @link(
      url: String
      as: String
      for: link__Purpose
      import: [link__Import]
    ) repeatable on SCHEMA

    scalar join__FieldSet

    enum join__Graph {
      ACCOUNTS @join__graph(name: "accounts", url: "http://0.0.0.0:4200/accounts")
      INVENTORY
        @join__graph(name: "inventory", url: "http://0.0.0.0:4200/inventory")
      PRODUCTS @join__graph(name: "products", url: "http://0.0.0.0:4200/products")
      REVIEWS @join__graph(name: "reviews", url: "http://0.0.0.0:4200/reviews")
    }

    scalar link__Import

    enum link__Purpose {
      """
      `SECURITY` features provide metadata necessary to securely resolve fields.
      """
      SECURITY

      """
      `EXECUTION` features provide metadata necessary for operation execution.
      """
      EXECUTION
    }

    type Product
      @join__type(graph: INVENTORY, key: "upc")
      @join__type(graph: PRODUCTS, key: "upc")
      @join__type(graph: REVIEWS, key: "upc") {
      upc: String!
      weight: Int
        @join__field(graph: INVENTORY, external: true)
        @join__field(graph: PRODUCTS)
      price: Int!
        @join__field(graph: INVENTORY, external: true)
        @join__field(graph: PRODUCTS)
        @requiresScopes(scopes: [["read:price"]])
      inStock: Boolean @join__field(graph: INVENTORY)
      shippingEstimate: Int
        @join__field(graph: INVENTORY, requires: "price weight")
        @requiresScopes(scopes: [["read:shipping"]])
      name: String @join__field(graph: PRODUCTS)
      reviews: [Review] @join__field(graph: REVIEWS)
      notes: String
        @join__field(graph: PRODUCTS)
        @requiresScopes(scopes: [["read:notes"], ["admin"]])
      internal: String
        @join__field(graph: PRODUCTS)
        @requiresScopes(scopes: [["read:internal", "admin"]])
    }

    type Query
      @join__type(graph: ACCOUNTS)
      @join__type(graph: INVENTORY)
      @join__type(graph: PRODUCTS)
      @join__type(graph: REVIEWS) {
      me: User @join__field(graph: ACCOUNTS) @authenticated
      user(id: ID!): User @join__field(graph: ACCOUNTS)
      users: [User] @join__field(graph: ACCOUNTS)
      topProducts(first: Int = 5): [Product] @join__field(graph: PRODUCTS)
    }

    type Review @join__type(graph: REVIEWS, key: "id") {
      id: ID!
      body: String @authenticated
      product: Product
      author: User @join__field(graph: REVIEWS, provides: "username")
    }

    interface SocialAccount @join__type(graph: ACCOUNTS) @authenticated {
      url: String!
      handle: String!
    }

    type TwitterAccount
      implements SocialAccount
      @join__implements(graph: ACCOUNTS, interface: "SocialAccount")
      @join__type(graph: ACCOUNTS)
      @authenticated {
      url: String!
      handle: String!
      followers: Int!
    }

    type GitHubAccount
      implements SocialAccount
      @join__implements(graph: ACCOUNTS, interface: "SocialAccount")
      @join__type(graph: ACCOUNTS)
      @authenticated {
      url: String!
      handle: String!
      repoCount: Int!
    }

    type User
      @join__type(graph: ACCOUNTS, key: "id")
      @join__type(graph: REVIEWS, key: "id") {
      id: ID!
      name: String @join__field(graph: ACCOUNTS)
      username: String
        @join__field(graph: ACCOUNTS)
        @join__field(graph: REVIEWS, external: true)
      birthday: Int
        @join__field(graph: ACCOUNTS)
        @requiresScopes(scopes: [["read:birthday"]])
      reviews: [Review] @join__field(graph: REVIEWS)
      socialAccounts: [SocialAccount!]! @join__field(graph: ACCOUNTS)
    }

    "#
}
