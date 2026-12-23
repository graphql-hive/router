use std::{fmt::Display, sync::Arc};

use crate::executor::operation_filter::PathSegment;
use crate::pipeline::authorization::metadata::AuthorizationMetadata;
use crate::pipeline::authorization::user_auth_context::UserAuthContext;
use crate::query_planner::{
    consumer_schema::ConsumerSchema,
    planner::doc::Parsed,
    state::supergraph_state::{OperationKind, SupergraphState},
};
use crate::{
    config::HiveRouterConfig,
    executor::{
        execution::client_request_details::JwtRequestDetails,
        introspection::schema::{SchemaMetadata, SchemaWithMetadata},
        response::graphql_error::GraphQLError,
        variables::VariableDefinition,
    },
};

use crate::pipeline::{
    authorization::{collect_required_policies, filter_unauthorized, AuthorizationError},
    normalize::{GraphQLNormalizationPayload, OperationIdentity},
};

struct SupergraphTestData {
    pub auth_metadata: AuthorizationMetadata,
    pub schema_metadata: SchemaMetadata<'static>,
}

/// What authorization makes of an operation: the paths it leaves out (the planner keeps them
/// out of the subgraph requests, the writer nulls them) and the errors it reports
enum AuthorizationDecision {
    NoChange,
    Modified {
        rejected: Vec<String>,
        errors: Vec<AuthorizationError>,
    },
}

impl Display for AuthorizationDecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthorizationDecision::NoChange => write!(f, "[NoChange]"),
            AuthorizationDecision::Modified { rejected, errors } => {
                let errors: Vec<String> = errors
                    .iter()
                    .map(GraphQLError::from)
                    .map(|e| {
                        format!(
                            "{} @ {}",
                            e.message,
                            e.extensions.affected_path.as_deref().unwrap_or_default()
                        )
                    })
                    .collect();
                write!(
                    f,
                    "[Modified]\nRejected: {rejected:?}\nErrors:   {errors:?}"
                )
            }
        }
    }
}

impl SupergraphTestData {
    fn decide(&self, scopes: Option<Vec<&str>>, operation: &'static str) -> AuthorizationDecision {
        self.decide_with_policies(scopes, &[], operation)
    }

    fn decide_with_policies(
        &self,
        scopes: Option<Vec<&str>>,
        granted_policies: &[&str],
        operation: &'static str,
    ) -> AuthorizationDecision {
        self.decide_on(scopes, granted_policies, self.normalize(operation))
    }

    fn decide_on(
        &self,
        scopes: Option<Vec<&str>>,
        granted_policies: &[&str],
        payload: GraphQLNormalizationPayload,
    ) -> AuthorizationDecision {
        let jwt = if let Some(scopes) = scopes {
            JwtRequestDetails::Authenticated {
                token: "asd".into(),
                prefix: None,
                claims: Default::default(),
                scopes: Some(scopes.iter().map(|s| s.to_string()).collect()),
            }
        } else {
            JwtRequestDetails::Unauthenticated
        };

        let user_context = UserAuthContext::from_jwt(&jwt, &self.auth_metadata)
            .with_granted_policies(granted_policies.iter().copied(), &self.auth_metadata);

        let variables = Default::default();
        let output = filter_unauthorized(
            &payload,
            &self.auth_metadata,
            &self.schema_metadata,
            &variables,
            &user_context,
            true,
        )
        .expect("test schema/operation should only reference fields declared in the schema");
        let Some(output) = output else {
            return AuthorizationDecision::NoChange;
        };
        let rejected = output
            .rejected_paths
            .iter()
            .map(|path| {
                path.iter()
                    .map(|segment| match segment {
                        PathSegment::Field(name) => name.to_string(),
                        PathSegment::Fragment(type_name) => format!("<{type_name}>"),
                    })
                    .collect::<Vec<_>>()
                    .join(".")
            })
            .collect();
        AuthorizationDecision::Modified {
            rejected,
            errors: output.errors.iter().map(AuthorizationError::from).collect(),
        }
    }

    /// Returns the policies the operation requires, sorted for stable assertions.
    fn required_policies(&self, operation: &'static str) -> Vec<String> {
        let payload = self.normalize(operation);

        let mut policies: Vec<String> = collect_required_policies(
            &HiveRouterConfig::default(),
            &payload,
            &self.auth_metadata,
            &self.schema_metadata,
            &Default::default(),
        )
        .expect("test schema/operation should only reference fields declared in the schema")
        .into_iter()
        .collect();

        policies.sort();
        policies
    }

    fn normalize(&self, operation: &'static str) -> GraphQLNormalizationPayload {
        let parsed = Arc::new(Parsed::new(operation.into()).unwrap());
        let (operation_kind, root_type_name) = match parsed.doc().ops[0].kind {
            crate::query_planner::planner::doc::OpKind::Mutation => {
                (OperationKind::Mutation, "Mutation")
            }
            _ => (OperationKind::Query, "Query"),
        };
        GraphQLNormalizationPayload {
            operation_name: None,
            operation_kind: operation_kind.clone(),
            root_type_name: root_type_name.to_string(),
            normalized_operation_hash: 0,
            operation_identity: OperationIdentity {
                name: None,
                operation_type: operation_kind,
                client_document_hash: "".to_string(),
            },
            variable_definitions: Arc::new(
                VariableDefinition::of_doc(
                    parsed.doc(),
                    None,
                    &self.schema_metadata,
                    Default::default(),
                )
                .into(),
            ),
            may_defer: false,
            defer_guards: Default::default(),
            has_introspection: false,
            introspects: false,
            rewritten_document: None,
            parsed,
        }
    }
}

fn build_supergraph_data(supergraph_sdl: &str) -> SupergraphTestData {
    // kept for the whole test
    let text = build_supergraph_sdl(supergraph_sdl).leak();
    let supergraph_state = SupergraphState::new(&crate::sdl::parse(text).unwrap());
    let consumer_schema = ConsumerSchema::new(text, false).unwrap();
    let schema_metadata = consumer_schema.schema_metadata();
    let auth_metadata = AuthorizationMetadata::build(&supergraph_state, &schema_metadata).unwrap();

    SupergraphTestData {
        auth_metadata,
        schema_metadata,
    }
}

static FED: &str = r#"
  schema
    @link(url: "https://specs.apollo.dev/link/v1.0")
    @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
    @link(url: "https://specs.apollo.dev/requiresScopes/v0.1", for: SECURITY)
    @link(url: "https://specs.apollo.dev/authenticated/v0.1", for: SECURITY)
    @link(url: "https://specs.apollo.dev/policy/v0.1", for: SECURITY)
  {
      query: Query
      mutation: Mutation
  }
  directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
  scalar link__Import
  enum link__Purpose { SECURITY EXECUTION }
  scalar federation__Scope
  scalar federation__Policy
  directive @requiresScopes(scopes: [[federation__Scope!]!]!) on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
  directive @authenticated on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
  directive @policy(policies: [[federation__Policy!]!]!) on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
"#;

fn build_supergraph_sdl(sdl: &str) -> String {
    format!("{}\n{}", FED, sdl)
}

#[cfg(test)]
mod field_authorization {
    use super::*;

    static BLOG_SCHEMA: &str = r#"
        type Query {
          posts: [Post!]
          me: User @requiresScopes(scopes: [["profile"]])
          node(id: ID!): Node
        }

        interface Node @requiresScopes(scopes: [["read:user"]]) {
            id: ID!
        }

        type Post implements Node {
          id: ID!
          title: String
          content: String
          author: User
          comments(first: Int = 5): [Comment!]
          internalNotes: SensitiveData
        }

        scalar SensitiveData @requiresScopes(scopes: [["internal", "audit"]])

        type Comment @requiresScopes(scopes: [["read:comment"]]) {
          id: ID!
          content: String
          author: User
        }

        type User implements Node @requiresScopes(scopes: [["read:user"]]) {
          id: ID!
          username: String @requiresScopes(scopes: [["read:username"]])
          email: String
        }
    "#;

    mod removes_unauthorized {
        use super::*;

        #[test]
        fn removes_field_without_required_scope() {
            let supergraph_data = build_supergraph_data(BLOG_SCHEMA);
            let decision = supergraph_data.decide(
                None,
                r#"
                query {
                  posts {
                    title
                  }
                  me {
                    username
                  }
                }
                "#,
            );

            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["me"]
            Errors:   ["Unauthorized field or type @ me"]
            "#);
        }

        #[test]
        fn removes_field_with_alias_when_unauthorized() {
            let supergraph_data = build_supergraph_data(BLOG_SCHEMA);
            let decision = supergraph_data.decide(
                None,
                "
                query {
                  posts {
                   title
                  }
                  my_account: me {
                    username
                  }
                }
              ",
            );

            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["my_account"]
            Errors:   ["Unauthorized field or type @ my_account"]
            "#);
        }

        #[test]
        fn removes_scalar_field_with_required_scopes() {
            let supergraph_data = build_supergraph_data(BLOG_SCHEMA);
            let decision = supergraph_data.decide(
                None,
                "
                query {
                  posts {
                    title
                    internalNotes
                  }
                }
                ",
            );

            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["posts.internalNotes"]
            Errors:   ["Unauthorized field or type @ posts.internalNotes"]
            "#);
        }

        #[test]
        fn removes_array_field_when_item_type_unauthorized() {
            let supergraph_data = build_supergraph_data(BLOG_SCHEMA);
            let decision = supergraph_data.decide(
                None,
                "
                query {
                  posts {
                    title
                    comments {
                      content
                      author {
                        username
                      }
                    }
                  }
                }
              ",
            );

            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["posts.comments"]
            Errors:   ["Unauthorized field or type @ posts.comments"]
            "#);
        }
    }
}

#[cfg(test)]
mod type_authorization {
    use super::*;

    mod interfaces {
        use super::*;

        static SECURED_INTERFACE_TYPE_SCHEMA: &str = r#"
            type Query {
                node(id: ID!): Node!
            }

            interface Node @requiresScopes(scopes: [["a", "c"], ["a", "d"], ["b", "c"], ["b", "d"]]) {
                id: ID
            }

            type Book implements Node @requiresScopes(scopes: [["a"], ["b"]]) {
                id: ID
                pages: Int
            }

            type Movie implements Node @requiresScopes(scopes: [["c"], ["d"]]) {
                id: ID
                minutes: Int
            }
        "#;

        #[test]
        fn removes_interface_field_without_scopes() {
            let supergraph_data = build_supergraph_data(SECURED_INTERFACE_TYPE_SCHEMA);
            let query = "
              query($id: ID!) {
                node(id: $id) {
                  id
                }
              }
            ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["node"]
            Errors:   ["Unauthorized field or type @ node"]
            "#);
        }

        #[test]
        fn removes_interface_field_with_partial_scopes() {
            let supergraph_data = build_supergraph_data(SECURED_INTERFACE_TYPE_SCHEMA);
            let query = "
              query($id: ID!) {
                node(id: $id) {
                  id
                }
              }
            ";

            let decision = supergraph_data.decide(Some(vec!["a"]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["node"]
            Errors:   ["Unauthorized field or type @ node"]
            "#);
        }

        #[test]
        fn allows_interface_field_with_required_scopes() {
            let supergraph_data = build_supergraph_data(SECURED_INTERFACE_TYPE_SCHEMA);
            let query = "
              query($id: ID!) {
                node(id: $id) {
                  id
                }
              }
            ";

            let decision = supergraph_data.decide(Some(vec!["a", "c"]), query);
            insta::assert_snapshot!(decision, @r#"
              [NoChange]
            "#);
        }

        #[test]
        fn disallows_typename_on_unauthorized_interface() {
            let supergraph_data = build_supergraph_data(SECURED_INTERFACE_TYPE_SCHEMA);
            let query = r#"
              query($id: ID!) {
                node(id: $id) {
                  __typename
                }
              }
            "#;

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["node"]
            Errors:   ["Unauthorized field or type @ node"]
            "#);
        }

        #[test]
        fn removes_implementing_types_without_combined_scopes() {
            let supergraph_data = build_supergraph_data(SECURED_INTERFACE_TYPE_SCHEMA);
            let query = "
              query($id: ID!) {
                node(id: $id) {
                  ... on Movie {
                    id
                  }
                  ... on Book {
                    id
                  }
                }
              }
            ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["node"]
            Errors:   ["Unauthorized field or type @ node"]
            "#);
        }

        #[test]
        fn removes_implementing_types_with_partial_combined_scopes() {
            let supergraph_data = build_supergraph_data(SECURED_INTERFACE_TYPE_SCHEMA);
            let query = "
              query($id: ID!) {
                node(id: $id) {
                  ... on Movie {
                    id
                  }
                  ... on Book {
                    id
                  }
                }
              }
            ";

            let decision = supergraph_data.decide(Some(vec!["a"]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["node"]
            Errors:   ["Unauthorized field or type @ node"]
            "#);

            let decision = supergraph_data.decide(Some(vec!["a", "b"]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["node"]
            Errors:   ["Unauthorized field or type @ node"]
            "#);
        }

        #[test]
        fn allows_implementing_types_with_required_combined_scopes() {
            let supergraph_data = build_supergraph_data(SECURED_INTERFACE_TYPE_SCHEMA);
            let query = "
              query($id: ID!) {
                node(id: $id) {
                  ... on Movie {
                    id
                  }
                  ... on Book {
                    id
                  }
                }
              }
            ";

            let decision = supergraph_data.decide(Some(vec!["a", "c"]), query);
            insta::assert_snapshot!(decision, @r#"
            [NoChange]
            "#);
        }

        static SECURED_INTERFACE_TYPE_FIELD_SCHEMA: &str = r#"
            type Query {
                media: Media!
            }

            interface Media {
                id: ID @requiresScopes(scopes: [["a", "b", "c", "d"]])
                title: String @requiresScopes(scopes: [["title"]])
                score: Int
            }

            type Book implements Media {
                id: ID @requiresScopes(scopes: [["a", "b"]])
                title: String @requiresScopes(scopes: [["title"]])
                score: Int
                pages: Int
            }

            type Movie implements I {
                id: ID @requiresScopes(scopes: [["c", "d"]])
                title: String
                score: Int
                minutes: Int
            }
        "#;

        #[test]
        fn field_scopes_override_interface_scopes_on_interface() {
            let supergraph_data = build_supergraph_data(SECURED_INTERFACE_TYPE_FIELD_SCHEMA);
            let query = "
              query {
                media {
                  id
                  score
                }
              }
            ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["media.id"]
            Errors:   ["Unauthorized field or type @ media.id"]
            "#);
        }

        #[test]
        fn field_scopes_override_interface_scopes_on_implementing_types() {
            let supergraph_data = build_supergraph_data(SECURED_INTERFACE_TYPE_FIELD_SCHEMA);
            let query = "
              query {
                media {
                  ... on Book {
                    id
                    score
                  }
                  ... on Movie {
                    id
                    score
                  }
                }
              }
            ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["media.<Book>.id", "media.<Movie>.id"]
            Errors:   ["Unauthorized field or type @ media.id", "Unauthorized field or type @ media.id"]
            "#);
        }

        #[test]
        fn removes_all_fields_when_multiple_unauthorized() {
            let supergraph_data = build_supergraph_data(SECURED_INTERFACE_TYPE_FIELD_SCHEMA);
            let query = "
              query {
                media {
                  id
                  title
                }
              }
            ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["media.id", "media.title"]
            Errors:   ["Unauthorized field or type @ media.id", "Unauthorized field or type @ media.title"]
            "#);
        }

        static SCHEMA_FOR_INTERFACE_TYPENAME: &str = r#"
          type Query {
            post(id: ID!): Post
          }

          interface Post @requiresScopes(scopes: [["b"]]) {
            id: ID!
            title: String! @requiresScopes(scopes: [["c"]])
          }

          type PublicBlog implements Post {
            id: ID!
            title: String!
          }

          type PrivateBlog implements Post @requiresScopes(scopes: [["b"]]) {
            id: ID!
            title: String! @requiresScopes(scopes: [["c"]])
            publishAt: String
          }
        "#;

        #[test]
        fn removes_interface_typename_in_fragment_without_scopes() {
            let supergraph_data = build_supergraph_data(SCHEMA_FOR_INTERFACE_TYPENAME);
            let query = r#"
              query {
                  post(id: "1") {
                    ... on PublicBlog {
                      __typename
                      title
                    }
                  }
                }
           "#;

            let decision = supergraph_data.decide(Some(vec!["profile"]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["post"]
            Errors:   ["Unauthorized field or type @ post"]
            "#);
        }

        #[test]
        fn removes_interface_typename_without_scopes() {
            let supergraph_data = build_supergraph_data(SCHEMA_FOR_INTERFACE_TYPENAME);
            let query = r#"
              query {
                  post(id: "1") {
                    __typename
                    ... on PublicBlog {
                      __typename
                      title
                    }
                  }
                }
           "#;

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["post"]
            Errors:   ["Unauthorized field or type @ post"]
            "#);
        }

        #[test]
        fn removes_interface_field_without_field_scopes() {
            let supergraph_data = build_supergraph_data(SCHEMA_FOR_INTERFACE_TYPENAME);
            let query = r#"
              query {
                  post(id: "1") {
                    title
                  }
                }
           "#;

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["post"]
            Errors:   ["Unauthorized field or type @ post"]
            "#);
        }

        #[test]
        fn removes_interface_field_with_type_scope_but_not_field_scope() {
            let supergraph_data = build_supergraph_data(SCHEMA_FOR_INTERFACE_TYPENAME);
            let query = r#"
              query {
                  post(id: "1") {
                    title
                  }
                }
           "#;

            let decision = supergraph_data.decide(Some(vec!["b"]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["post.title", "post"]
            Errors:   ["Unauthorized field or type @ post.title"]
            "#);
        }

        #[test]
        fn allows_interface_field_with_all_required_scopes() {
            let supergraph_data = build_supergraph_data(SCHEMA_FOR_INTERFACE_TYPENAME);
            let query = r#"
              query {
                  post(id: "1") {
                    title
                  }
                }
           "#;

            let decision = supergraph_data.decide(Some(vec!["b", "c"]), query);
            insta::assert_snapshot!(decision, @r#"
              [NoChange]
            "#);
        }
    }

    mod unions {
        use super::*;

        static UNION_SCHEMA: &str = r#"
          type Query {
              media: Media!
          }

          union Media = Book | Movie

          type Book @requiresScopes(scopes: [["a", "b"]]) {
            title: String
          }

          type Movie @requiresScopes(scopes: [["c", "d"]]) {
            title: String
          }
       "#;

        /// Resolving __typename is allowed since it does not reveal any data.
        ///
        /// In case it's being queried by itself, we do not implement any logic to protect it.
        #[test]
        fn allows_bare_typename_on_a_union_field_regardless_of_member_scopes() {
            let supergraph_data = build_supergraph_data(UNION_SCHEMA);
            let query = "
              query {
                media {
                  __typename
                }
              }
           ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @"[NoChange]");
        }

        /// Each fragment (and concrete type) is authorized independently against its own member's
        /// scopes
        #[test]
        fn removes_all_unauthorized_union_member_fragments() {
            let supergraph_data = build_supergraph_data(UNION_SCHEMA);
            let query = "
              query {
                media {
                  ... on Book {
                    title
                  }
                  ... on Movie {
                    title
                  }
                }
              }
           ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["media.<Book>.title", "media.<Movie>.title"]
            Errors:   ["Unauthorized field or type @ media", "Unauthorized field or type @ media"]
            "#);
        }

        /// This test ensures that we apply scope validation correctly on unions.
        /// Since we know the concrete type statically, we should be able to apply
        /// member-specific scopes without combining them with the union's own scopes.
        ///
        /// Previously, the authz logic was merging the union member's scopes into one big
        /// rule. But that's wrong since it gates all variations of the union.
        ///
        /// In the schema here, both rules were applied, so in order to access `media`, a token needs to ahve
        /// ALL `a` + `b` + `c` + `d` scopes.
        #[test]
        fn union_members_are_authorized_independently_of_each_other() {
            let supergraph_data = build_supergraph_data(
                r#"
                type Query {
                  media: Media!
                }

                union Media = Book | Movie

                type Book @requiresScopes(scopes: [["a", "b"]]) {
                  author: String
                }

                type Movie @requiresScopes(scopes: [["c", "d"]]) {
                  director: String
                }
                "#,
            );
            let query = "
              query {
                media {
                  ... on Book {
                    author
                  }
                  ... on Movie {
                    director
                  }
                }
              }
           ";

            let decision = supergraph_data.decide(Some(vec!["a", "b"]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["media.<Movie>.director"]
            Errors:   ["Unauthorized field or type @ media"]
            "#);

            let decision = supergraph_data.decide(Some(vec!["c", "d"]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["media.<Book>.author"]
            Errors:   ["Unauthorized field or type @ media"]
            "#);
        }

        /// `Book` and `Movie` both have a `title` field with the same response key.
        ///
        /// Previously, having access to only one of them ended up with an empty output,
        /// because the accessible type's field was also wiped out: rejected paths were
        /// tracked purely by flattened response key (`media.title`).
        #[test]
        fn shared_field_name_across_union_members_is_authorized_independently() {
            let supergraph_data = build_supergraph_data(UNION_SCHEMA);
            let query = "
              query {
                media {
                  ... on Book {
                    title
                  }
                  ... on Movie {
                    title
                  }
                }
              }
           ";

            let decision = supergraph_data.decide(Some(vec!["a", "b"]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["media.<Movie>.title"]
            Errors:   ["Unauthorized field or type @ media"]
            "#);
        }

        /// `user` written twice, one with only a denied field: the other one's fields stay
        #[test]
        fn a_field_written_twice_keeps_what_the_other_one_has() {
            let supergraph_data = build_supergraph_data(
                r#"
                type Query {
                  user: User
                  me: User!
                  box: Box
                }

                type Box {
                  me: User!
                }

                type User {
                  name: String
                  email: String @requiresScopes(scopes: [["a"]])
                }
                "#,
            );
            for (query, field) in [
                ("{ user { email } user { name } }", "user"),
                ("{ user { name } user { email } }", "user"),
                ("{ me { email } me { name } }", "me"),
                ("{ box { me { email } me { name } } }", "box.me"),
            ] {
                let decision = supergraph_data.decide(None, query);
                assert_eq!(
                    decision.to_string(),
                    format!(
                        "[Modified]\nRejected: [\"{field}.email\"]\nErrors:   [\"Unauthorized field or type @ {field}.email\"]"
                    ),
                    "{query}"
                );
            }
            // nothing left in either: `user` stays, `email` is null
            let decision = supergraph_data.decide(None, "{ user { email } user { email } }");
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["user.email", "user.email"]
            Errors:   ["Unauthorized field or type @ user.email"]
            "#);
        }

        /// `... on Node` inside a union: `Doc.note`'s own rule counts, not just `Node.note`'s
        #[test]
        fn interface_fragment_in_a_union_checks_each_member_field() {
            let supergraph_data = build_supergraph_data(
                r#"
                type Query {
                  search: [SearchResult!]!
                }

                interface Node {
                  id: ID!
                  note: String
                }

                type Doc implements Node {
                  id: ID!
                  note: String @requiresScopes(scopes: [["a"]])
                }

                type Img implements Node {
                  id: ID!
                  note: String
                }

                union SearchResult = Doc | Img
                "#,
            );
            let query = "
              query {
                search {
                  ... on Node {
                    id
                    note
                  }
                }
              }
           ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["search.<Doc>.note"]
            Errors:   ["Unauthorized field or type @ search.note"]
            "#);
        }

        #[test]
        fn denied_interface_field_keeps_an_open_type_fragment() {
            let supergraph_data = build_supergraph_data(
                r#"
                type Query {
                  nodes: [Node!]!
                }

                interface Node {
                  id: ID!
                  label: String @requiresScopes(scopes: [["a"]])
                }

                type Doc implements Node {
                  id: ID!
                  label: String
                }

                type Img implements Node {
                  id: ID!
                  label: String
                }
                "#,
            );
            // Img's `label` is asked for on Img, which is open: only Doc's goes
            let query = "
              query {
                nodes {
                  ... on Node { label }
                  ... on Img { label }
                }
              }
           ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["nodes.<Doc>.label"]
            Errors:   ["Unauthorized field or type @ nodes.label"]
            "#);
        }

        #[test]
        fn allows_union_field_with_all_member_scopes() {
            let supergraph_data = build_supergraph_data(UNION_SCHEMA);
            let query = "
              query {
                media {
                  ... on Book {
                    title
                  }
                  ... on Movie {
                    title
                  }
                }
              }
           ";

            let decision = supergraph_data.decide(Some(vec!["a", "b", "c", "d"]), query);
            insta::assert_snapshot!(decision, @r#"
            [NoChange]
            "#);
        }
    }
}

#[cfg(test)]
mod fragments {
    use super::*;

    static BLOG_SCHEMA: &str = r#"
        type Query {
          posts: [Post!]
          me: User @requiresScopes(scopes: [["profile"]])
          node(id: ID!): Node
        }

        interface Node @requiresScopes(scopes: [["read:user"]]) {
            id: ID!
        }

        type Post implements Node {
          id: ID!
          title: String
          content: String
          author: User
          comments(first: Int = 5): [Comment!]
        }

        type Comment @requiresScopes(scopes: [["read:comment"]]) {
          id: ID!
          content: String
          author: User
        }

        type User implements Node @requiresScopes(scopes: [["read:user"]]) {
          id: ID!
          username: String @requiresScopes(scopes: [["read:username"]])
          email: String
        }
    "#;

    mod inline_fragments {
        use super::*;

        #[test]
        fn removes_inline_fragment_on_unauthorized_type() {
            let supergraph_data = build_supergraph_data(BLOG_SCHEMA);
            let query = r#"
              query {
                posts {
                  title
                }
                node(id: "id") {
                  id
                  ... on User {
                    uid: id
                    username
                  }
                }
              }
            "#;

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["node"]
            Errors:   ["Unauthorized field or type @ node"]
            "#);
        }

        #[test]
        fn removes_unauthorized_field_inside_inline_fragment() {
            let supergraph_data = build_supergraph_data(BLOG_SCHEMA);
            let query = r#"
              query {
                posts {
                  title
                }
                node(id: "id") {
                  id
                  ... on User {
                    uid: id
                    username
                  }
                }
              }
            "#;

            let decision = supergraph_data.decide(Some(vec!["read:user"]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["node.<User>.username"]
            Errors:   ["Unauthorized field or type @ node.username"]
            "#);
        }

        #[test]
        fn allows_inline_fragment_with_all_required_scopes() {
            let supergraph_data = build_supergraph_data(BLOG_SCHEMA);
            let query = r#"
              query {
                posts {
                  title
                }
                node(id: "id") {
                  id
                  ... on User {
                    uid: id
                    username
                  }
                }
              }
            "#;

            let decision = supergraph_data.decide(Some(vec!["read:user", "read:username"]), query);
            insta::assert_snapshot!(decision, @r#"
              [NoChange]
            "#);
        }
    }

    mod named_fragments {
        use super::*;

        #[test]
        fn removes_unauthorized_fields_from_named_fragment() {
            let supergraph_data = build_supergraph_data(BLOG_SCHEMA);
            let query = "
            query {
                posts {
                    title
                    ...PostWithComments
                }
            }

            fragment PostWithComments on Post {
                comments {
                    content
                }
            }
          ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["posts.comments"]
            Errors:   ["Unauthorized field or type @ posts.comments"]
            "#);
        }

        #[test]
        fn removes_entire_named_fragment_when_type_unauthorized() {
            let supergraph_data = build_supergraph_data(BLOG_SCHEMA);
            let query = r#"
            query {
                posts {
                    title
                }
                node(id: "id") {
                    id
                    ...UserFragment
                }
            }

            fragment UserFragment on User {
                uid: id
                username
            }
          "#;

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["node"]
            Errors:   ["Unauthorized field or type @ node"]
            "#);
        }

        #[test]
        fn allows_named_fragment_with_type_scope_removes_unauthorized_field() {
            let supergraph_data = build_supergraph_data(BLOG_SCHEMA);
            let query = r#"
            query {
                posts {
                    title
                }
                node(id: "id") {
                    id
                    ...UserFragment
                }
            }

            fragment UserFragment on User {
                uid: id
                username
            }
          "#;

            let decision = supergraph_data.decide(Some(vec!["read:user"]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["node.<User>.username"]
            Errors:   ["Unauthorized field or type @ node.username"]
            "#);
        }

        #[test]
        fn allows_named_fragment_with_all_required_scopes() {
            let supergraph_data = build_supergraph_data(BLOG_SCHEMA);
            let query = r#"
            query {
                posts {
                    title
                }
                node(id: "id") {
                    id
                    ...UserFragment
                }
            }

            fragment UserFragment on User {
                uid: id
                username
            }
          "#;

            let decision = supergraph_data.decide(Some(vec!["read:user", "read:username"]), query);
            insta::assert_snapshot!(decision, @r#"
              [NoChange]
            "#);
        }
    }
}

#[cfg(test)]
mod variable_cleanup {
    use super::*;

    static VARIABLE_SCHEMA: &str = r#"
        type Query {
            version: String
            node(id: ID!): Node!
        }

        interface Node @requiresScopes(scopes: [["a", "c"], ["a", "d"], ["b", "c"], ["b", "d"]]) {
            id: ID
        }

        type Book implements Node @requiresScopes(scopes: [["a"], ["b"]]) {
            id: ID
            pages: Int
        }

        type Movie implements Node @requiresScopes(scopes: [["c"], ["d"]]) {
            id: ID
            minutes: Int
        }
    "#;

    #[test]
    fn removes_unused_variable_when_field_removed() {
        let supergraph_data = build_supergraph_data(VARIABLE_SCHEMA);
        let query = r#"
          query($id: ID!) {
            version
            node(id: $id) {
              __typename
            }
          }
        "#;

        let decision = supergraph_data.decide(None, query);
        insta::assert_snapshot!(decision, @r#"
        [Modified]
        Rejected: ["node"]
        Errors:   ["Unauthorized field or type @ node"]
        "#);
    }
}

#[cfg(test)]
mod mutations {
    use super::*;

    // with defer off a deferred fragment is plain: a rejected non-null field in it takes
    // the mutation field out, so the mutation never runs
    #[test]
    fn defer_off_takes_the_mutation_out() {
        let supergraph_data = build_supergraph_data(
            r#"
            type Query { ok: Boolean }
            type Mutation { createOrder: Order }
            type Order { id: ID! secret: String! @authenticated }
        "#,
        );
        let query = "mutation { createOrder { id ... @defer { secret } } }";
        let off = supergraph_data.decide(None, query);
        insta::assert_snapshot!(off, @r#"
        [Modified]
        Rejected: ["createOrder.secret", "createOrder"]
        Errors:   ["Unauthorized field or type @ createOrder.secret"]
        "#);
        let mut payload = supergraph_data.normalize(query);
        payload.may_defer = true;
        let on = supergraph_data.decide_on(None, &[], payload);
        insta::assert_snapshot!(on, @r#"
        [Modified]
        Rejected: ["createOrder.secret"]
        Errors:   ["Unauthorized field or type @ createOrder.secret"]
        "#);
    }

    // `create { name } create { id }` is one response field: the denied non-null `id` takes
    // both copies out of the requests, so the mutation never runs. Same with defer off or on,
    // a deferred copy still fails on its own.
    #[test]
    fn split_selection_takes_every_copy_out() {
        let supergraph_data = build_supergraph_data(
            r#"
            type Query { ok: Boolean }
            type Mutation { create: Product! }
            type Product { id: ID! @authenticated name: String }
        "#,
        );
        let rejected = |query, defer| rejected_fields(&supergraph_data, query, defer);
        let split = "mutation { create { name } create { id } }";
        assert_eq!(rejected(split, false), "create,create,id");
        let merged = "mutation { create { name id } }";
        assert_eq!(rejected(merged, false), "create,id");
        // the deferred copy goes, the primary one stays
        let deferred = "mutation { create { name } ... @defer { create { id } } }";
        assert_eq!(rejected(deferred, true), "create,id");
    }

    // the primary `user` is nulled, so the deferred copy has nothing to fill in: out of the
    // requests too
    #[test]
    fn deferred_copy_goes_with_the_primary_one() {
        let supergraph_data = build_supergraph_data(
            r#"
            type Query { user: User }
            type User { secret: String! @authenticated public: String }
        "#,
        );
        let query = "{ user { secret } ... @defer { user { public } } }";
        assert_eq!(
            rejected_fields(&supergraph_data, query, true),
            "secret,user,user"
        );
    }

    // with validation skipped only the last fragment of a name was checked for cycles, so
    // the walk has to pick that one too. The first `F` spreads itself.
    #[test]
    fn duplicate_fragment_names_use_the_last_one() {
        let supergraph_data = build_supergraph_data(
            r#"
            type Query { user: User }
            type User { id: ID friends: [User] secret: String @authenticated }
        "#,
        );
        let query = "query { user { ...F secret } } fragment F on User { friends { ...F } } fragment F on User { id }";
        assert_eq!(rejected_fields(&supergraph_data, query, false), "secret");
    }

    /// The written fields left out of the requests for an unauthenticated user, sorted
    fn rejected_fields(data: &SupergraphTestData, query: &'static str, defer: bool) -> String {
        let mut payload = data.normalize(query);
        payload.may_defer = defer;
        let user_context =
            UserAuthContext::from_jwt(&JwtRequestDetails::Unauthenticated, &data.auth_metadata);
        let variables = Default::default();
        let output = filter_unauthorized(
            &payload,
            &data.auth_metadata,
            &data.schema_metadata,
            &variables,
            &user_context,
            true,
        )
        .unwrap()
        .unwrap();
        let fields = &payload.parsed.doc().fields;
        let mut names = output
            .rejected_fields
            .iter()
            .map(|&i| fields[i as usize].name)
            .collect::<Vec<_>>();
        names.sort_unstable();
        names.join(",")
    }

    // A copy `@skip`/`@include` leaves out of this request is still a denied field: out of the
    // plan like the other copy, so the subgraph isn't asked for it. Only the copy that's in
    // gets an error and a nulled path.
    #[test]
    fn skipped_copy_of_a_denied_field_is_out_of_the_plan() {
        let supergraph_data = build_supergraph_data(
            r#"
            type Query { me: User }
            type User { id: ID name: String @authenticated }
        "#,
        );
        let filter = |query: &'static str| {
            let payload = supergraph_data.normalize(query);
            let user_context = UserAuthContext::from_jwt(
                &JwtRequestDetails::Unauthenticated,
                &supergraph_data.auth_metadata,
            );
            let variables = Default::default();
            let output = filter_unauthorized(
                &payload,
                &supergraph_data.auth_metadata,
                &supergraph_data.schema_metadata,
                &variables,
                &user_context,
                true,
            )
            .unwrap()
            .unwrap();
            let fields = &payload.parsed.doc().fields;
            let names: Vec<_> = output
                .rejected_fields
                .iter()
                .map(|&i| fields[i as usize].name)
                .collect();
            (
                names.join(","),
                output.errors.len(),
                output.rejected_paths.len(),
            )
        };
        assert_eq!(
            filter("{ me { name @skip(if: true) name } }"),
            ("name,name".into(), 1, 1)
        );
        // only the skipped copy: out of the plan, nothing to report or null
        assert_eq!(
            filter("{ me { id name @include(if: false) } }"),
            ("name".into(), 0, 0)
        );
        assert_eq!(
            filter("{ me { id ... @skip(if: true) { name } } }"),
            ("name".into(), 0, 0)
        );
    }

    static MUTATION_SCHEMA: &str = r#"
        type Query {
            posts: [Post!]
            me: User
        }

        type Mutation @requiresScopes(scopes: [["user:write"]]) {
            createPost(title: String!, content: String!): Post @requiresScopes(scopes: [["post:write"]])
            updatePost(id: ID!, title: String): Post @requiresScopes(scopes: [["post:write"]])
            deletePost(id: ID!): Boolean
            addComment(postId: ID!, content: String!): Comment
            publishPost(id: ID!): Post @requiresScopes(scopes: [["post:publish"]])
        }

        type Post {
            id: ID!
            title: String
            content: String
            author: User
        }

        type Comment {
            id: ID!
            content: String
        }

        type User {
            id: ID!
            username: String
        }
    "#;

    mod removes_unauthorized {
        use super::*;

        #[test]
        fn removes_entire_mutation_without_type_scope() {
            let supergraph_data = build_supergraph_data(MUTATION_SCHEMA);
            let query = r#"
                mutation {
                    createPost(title: "Hello", content: "World") {
                        id
                        title
                    }
                }
            "#;

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["createPost"]
            Errors:   ["Unauthorized field or type @ createPost"]
            "#);
        }

        #[test]
        fn removes_mutation_field_without_field_scope() {
            let supergraph_data = build_supergraph_data(MUTATION_SCHEMA);
            let query = r#"
                mutation {
                    createPost(title: "Hello", content: "World") {
                        id
                        title
                    }
                }
            "#;

            let decision = supergraph_data.decide(Some(vec!["user:write"]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["createPost"]
            Errors:   ["Unauthorized field or type @ createPost"]
            "#);
        }

        #[test]
        fn removes_specific_mutation_field_keeps_others() {
            let supergraph_data = build_supergraph_data(MUTATION_SCHEMA);
            let query = r#"
                mutation {
                    deletePost(id: "1")
                    createPost(title: "Hello", content: "World") {
                        id
                    }
                }
            "#;

            let decision = supergraph_data.decide(Some(vec!["user:write"]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["createPost"]
            Errors:   ["Unauthorized field or type @ createPost"]
            "#);
        }

        #[test]
        fn removes_multiple_unauthorized_mutation_fields() {
            let supergraph_data = build_supergraph_data(MUTATION_SCHEMA);
            let query = r#"
                mutation {
                    createPost(title: "Hello", content: "World") {
                        id
                    }
                    publishPost(id: "1") {
                        id
                    }
                    deletePost(id: "2")
                }
            "#;

            let decision = supergraph_data.decide(Some(vec!["user:write"]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["createPost", "publishPost"]
            Errors:   ["Unauthorized field or type @ createPost", "Unauthorized field or type @ publishPost"]
            "#);
        }
    }

    mod allows_with_scopes {
        use super::*;

        #[test]
        fn allows_mutation_with_type_and_field_scopes() {
            let supergraph_data = build_supergraph_data(MUTATION_SCHEMA);
            let query = r#"
                mutation {
                    createPost(title: "Hello", content: "World") {
                        id
                        title
                    }
                }
            "#;

            let decision = supergraph_data.decide(Some(vec!["user:write", "post:write"]), query);
            insta::assert_snapshot!(decision, @r#"
            [NoChange]
            "#);
        }

        #[test]
        fn allows_mutation_field_without_additional_scope() {
            let supergraph_data = build_supergraph_data(MUTATION_SCHEMA);
            let query = r#"
                mutation {
                    deletePost(id: "1")
                    addComment(postId: "1", content: "Nice!") {
                        id
                    }
                }
            "#;

            let decision = supergraph_data.decide(Some(vec!["user:write"]), query);
            insta::assert_snapshot!(decision, @r#"
            [NoChange]
            "#);
        }

        #[test]
        fn allows_multiple_mutations_with_different_scopes() {
            let supergraph_data = build_supergraph_data(MUTATION_SCHEMA);
            let query = r#"
                mutation {
                    createPost(title: "Hello", content: "World") {
                        id
                    }
                    publishPost(id: "1") {
                        id
                    }
                }
            "#;

            let decision = supergraph_data.decide(
                Some(vec!["user:write", "post:write", "post:publish"]),
                query,
            );
            insta::assert_snapshot!(decision, @r#"
            [NoChange]
            "#);
        }
    }

    mod mixed_authorization {
        use super::*;

        #[test]
        fn allows_some_mutations_removes_others() {
            let supergraph_data = build_supergraph_data(MUTATION_SCHEMA);
            let query = r#"
                mutation {
                    createPost(title: "Hello", content: "World") {
                        id
                        title
                    }
                    deletePost(id: "2")
                    publishPost(id: "3") {
                        id
                    }
                }
            "#;

            let decision = supergraph_data.decide(Some(vec!["user:write", "post:write"]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["publishPost"]
            Errors:   ["Unauthorized field or type @ publishPost"]
            "#);
        }
    }

    mod with_variables {
        use super::*;

        #[test]
        fn removes_unused_variables_in_mutation() {
            let supergraph_data = build_supergraph_data(MUTATION_SCHEMA);
            let query = r#"
                mutation($title: String!, $content: String!, $id: ID!) {
                    createPost(title: $title, content: $content) {
                        id
                        title
                    }
                    deletePost(id: $id)
                }
            "#;

            let decision = supergraph_data.decide(Some(vec!["user:write"]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["createPost"]
            Errors:   ["Unauthorized field or type @ createPost"]
            "#);
        }

        #[test]
        fn keeps_all_variables_when_mutations_authorized() {
            let supergraph_data = build_supergraph_data(MUTATION_SCHEMA);
            let query = r#"
                mutation($title: String!, $content: String!) {
                    createPost(title: $title, content: $content) {
                        id
                        title
                    }
                }
            "#;

            let decision = supergraph_data.decide(Some(vec!["user:write", "post:write"]), query);
            insta::assert_snapshot!(decision, @r#"
            [NoChange]
            "#);
        }
    }

    mod return_type_authorization {
        use super::*;

        static MUTATION_WITH_SECURED_RETURN_SCHEMA: &str = r#"
            type Query {
                posts: [Post!]
            }

            type Mutation {
                createPost(title: String!, content: String!): Post
                createUser(username: String!): User
            }

            type Post {
                id: ID!
                title: String
            }

            type User @requiresScopes(scopes: [["read:user"]]) {
                id: ID!
                username: String
            }
        "#;

        #[test]
        fn removes_mutation_when_return_type_unauthorized() {
            let supergraph_data = build_supergraph_data(MUTATION_WITH_SECURED_RETURN_SCHEMA);
            let query = r#"
                mutation {
                    createUser(username: "john") {
                        id
                        username
                    }
                }
            "#;

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["createUser"]
            Errors:   ["Unauthorized field or type @ createUser"]
            "#);
        }

        #[test]
        fn allows_mutation_when_return_type_authorized() {
            let supergraph_data = build_supergraph_data(MUTATION_WITH_SECURED_RETURN_SCHEMA);
            let query = r#"
                mutation {
                    createUser(username: "john") {
                        id
                        username
                    }
                }
            "#;

            let decision = supergraph_data.decide(Some(vec!["read:user"]), query);
            insta::assert_snapshot!(decision, @r#"
            [NoChange]
            "#);
        }

        #[test]
        fn allows_authorized_mutation_removes_unauthorized_return_fields() {
            let supergraph_data = build_supergraph_data(MUTATION_WITH_SECURED_RETURN_SCHEMA);
            let query = r#"
                mutation {
                    createPost(title: "Hello", content: "World") {
                        id
                        title
                    }
                    createUser(username: "john") {
                        id
                        username
                    }
                }
            "#;

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["createUser"]
            Errors:   ["Unauthorized field or type @ createUser"]
            "#);
        }
    }
}

#[cfg(test)]
mod authenticated_directive {
    use super::*;

    static AUTHENTICATED_SCHEMA: &str = r#"
        type Query {
            publicPosts: [Post!]
            me: User @authenticated
            profile: Profile @authenticated
        }

        type Mutation {
            createPost(title: String!): Post
            updateProfile(name: String!): Profile
        }

        type Post {
            id: ID!
            title: String
            author: User
        }

        type User @authenticated {
            id: ID!
            username: String
            email: String
        }

        type Profile {
            id: ID!
            name: String
            bio: String
        }
    "#;

    mod field_level {
        use super::*;

        #[test]
        fn removes_authenticated_field_when_unauthenticated() {
            let supergraph_data = build_supergraph_data(AUTHENTICATED_SCHEMA);
            let query = "
                query {
                    publicPosts {
                        id
                        title
                    }
                    me {
                        id
                        username
                    }
                }
            ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["me"]
            Errors:   ["Unauthorized field or type @ me"]
            "#);
        }

        #[test]
        fn allows_authenticated_field_when_authenticated() {
            let supergraph_data = build_supergraph_data(AUTHENTICATED_SCHEMA);
            let query = "
                query {
                    publicPosts {
                        id
                    }
                    me {
                        id
                        username
                    }
                }
            ";

            // Empty scopes array means authenticated but no scopes
            let decision = supergraph_data.decide(Some(vec![]), query);
            insta::assert_snapshot!(decision, @r#"
            [NoChange]
            "#);
        }

        #[test]
        fn removes_authenticated_field_with_authenticated_return_type() {
            let supergraph_data = build_supergraph_data(AUTHENTICATED_SCHEMA);
            let query = "
                query {
                    profile {
                        id
                        name
                    }
                }
            ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["profile"]
            Errors:   ["Unauthorized field or type @ profile"]
            "#);
        }
    }

    mod type_level {
        use super::*;

        #[test]
        fn removes_field_when_return_type_requires_authentication() {
            let supergraph_data = build_supergraph_data(AUTHENTICATED_SCHEMA);
            let query = "
                query {
                    publicPosts {
                        id
                        title
                        author {
                            id
                            username
                        }
                    }
                }
            ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["publicPosts.author"]
            Errors:   ["Unauthorized field or type @ publicPosts.author"]
            "#);
        }

        #[test]
        fn allows_authenticated_type_when_authenticated() {
            let supergraph_data = build_supergraph_data(AUTHENTICATED_SCHEMA);
            let query = "
                query {
                    publicPosts {
                        id
                        author {
                            id
                            username
                        }
                    }
                }
            ";

            let decision = supergraph_data.decide(Some(vec![]), query);
            insta::assert_snapshot!(decision, @r#"
            [NoChange]
            "#);
        }
    }

    mod mutation_type_level {
        use super::*;

        static MUTATION_TYPE_AUTHENTICATED_SCHEMA: &str = r#"
            type Query {
                publicPosts: [Post!]
            }

            type Mutation @authenticated {
                createPost(title: String!): Post
                updateProfile(name: String!): Profile
            }

            type Post {
                id: ID!
                title: String
            }

            type Profile {
                id: ID!
                name: String
            }
        "#;

        #[test]
        fn removes_entire_mutation_type_when_unauthenticated() {
            let supergraph_data = build_supergraph_data(MUTATION_TYPE_AUTHENTICATED_SCHEMA);
            let query = "
                mutation {
                    createPost(title: \"Hello\") {
                        id
                        title
                    }
                }
            ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["createPost"]
            Errors:   ["Unauthorized field or type @ createPost"]
            "#);
        }

        #[test]
        fn allows_mutation_type_when_authenticated() {
            let supergraph_data = build_supergraph_data(MUTATION_TYPE_AUTHENTICATED_SCHEMA);
            let query = "
                mutation {
                    createPost(title: \"Hello\") {
                        id
                        title
                    }
                }
            ";

            let decision = supergraph_data.decide(Some(vec![]), query);
            insta::assert_snapshot!(decision, @r#"
            [NoChange]
            "#);
        }

        #[test]
        fn removes_all_mutation_fields_when_mutation_type_unauthenticated() {
            let supergraph_data = build_supergraph_data(MUTATION_TYPE_AUTHENTICATED_SCHEMA);
            let query = "
                mutation {
                    createPost(title: \"Hello\") {
                        id
                    }
                    updateProfile(name: \"John\") {
                        id
                        name
                    }
                }
            ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["createPost", "updateProfile"]
            Errors:   ["Unauthorized field or type @ createPost", "Unauthorized field or type @ updateProfile"]
            "#);
        }
    }

    mod query_type_level {
        use super::*;

        static QUERY_TYPE_AUTHENTICATED_SCHEMA: &str = r#"
            type Query @authenticated {
                posts: [Post!]
                me: User
            }

            type Post {
                id: ID!
                title: String
            }

            type User {
                id: ID!
                username: String
            }
        "#;

        #[test]
        fn removes_entire_query_type_when_unauthenticated() {
            let supergraph_data = build_supergraph_data(QUERY_TYPE_AUTHENTICATED_SCHEMA);
            let query = "
                query {
                    posts {
                        id
                        title
                    }
                }
            ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["posts"]
            Errors:   ["Unauthorized field or type @ posts"]
            "#);
        }

        #[test]
        fn allows_query_type_when_authenticated() {
            let supergraph_data = build_supergraph_data(QUERY_TYPE_AUTHENTICATED_SCHEMA);
            let query = "
                query {
                    posts {
                        id
                        title
                    }
                }
            ";

            let decision = supergraph_data.decide(Some(vec![]), query);
            insta::assert_snapshot!(decision, @r#"
            [NoChange]
            "#);
        }

        #[test]
        fn removes_all_query_fields_when_query_type_unauthenticated() {
            let supergraph_data = build_supergraph_data(QUERY_TYPE_AUTHENTICATED_SCHEMA);
            let query = "
                query {
                    posts {
                        id
                    }
                    me {
                        id
                        username
                    }
                }
            ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["posts", "me"]
            Errors:   ["Unauthorized field or type @ posts", "Unauthorized field or type @ me"]
            "#);
        }
    }

    mod non_nullable_root_fields {
        use super::*;

        static NON_NULLABLE_QUERY_SCHEMA: &str = r#"
            type Query @authenticated {
                user: User!
                posts: [Post!]
            }

            type User {
                id: ID!
                username: String
            }

            type Post {
                id: ID!
                title: String
            }
        "#;

        static NON_NULLABLE_MUTATION_SCHEMA: &str = r#"
            type Query {
                posts: [Post!]
            }

            type Mutation @authenticated {
                createUser(name: String!): User!
                deletePost(id: ID!): Boolean
            }

            type User {
                id: ID!
                username: String
            }

            type Post {
                id: ID!
                title: String
            }
        "#;

        static MIXED_NULLABILITY_SCHEMA: &str = r#"
            type Query @authenticated {
                requiredUser: User!
                optionalUser: User
                requiredPosts: [Post!]!
                optionalPosts: [Post!]
            }

            type User {
                id: ID!
                username: String
            }

            type Post {
                id: ID!
                title: String
            }
        "#;

        #[test]
        fn marks_non_nullable_query_field_correctly() {
            let supergraph_data = build_supergraph_data(NON_NULLABLE_QUERY_SCHEMA);
            let query = "
                query {
                    user {
                        id
                        username
                    }
                }
            ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["user"]
            Errors:   ["Unauthorized field or type @ user"]
            "#);
        }

        #[test]
        fn marks_non_nullable_mutation_field_correctly() {
            let supergraph_data = build_supergraph_data(NON_NULLABLE_MUTATION_SCHEMA);
            let mutation = "
                mutation {
                    createUser(name: \"Alice\") {
                        id
                        username
                    }
                }
            ";

            let decision = supergraph_data.decide(None, mutation);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["createUser"]
            Errors:   ["Unauthorized field or type @ createUser"]
            "#);
        }

        #[test]
        fn handles_mixed_nullability_in_query() {
            let supergraph_data = build_supergraph_data(MIXED_NULLABILITY_SCHEMA);
            let query = "
                query {
                    requiredUser {
                        id
                    }
                    optionalUser {
                        id
                    }
                    requiredPosts {
                        id
                    }
                    optionalPosts {
                        id
                    }
                }
            ";

            let decision = supergraph_data.decide(None, query);
            // All fields should be removed, and has_non_null_unauthorized should be true
            // due to requiredUser and requiredPosts being non-nullable
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["requiredUser", "optionalUser", "requiredPosts", "optionalPosts"]
            Errors:   ["Unauthorized field or type @ requiredUser", "Unauthorized field or type @ optionalUser", "Unauthorized field or type @ requiredPosts", "Unauthorized field or type @ optionalPosts"]
            "#);
        }

        #[test]
        fn allows_non_nullable_field_when_authenticated() {
            let supergraph_data = build_supergraph_data(NON_NULLABLE_QUERY_SCHEMA);
            let query = "
                query {
                    user {
                        id
                        username
                    }
                }
            ";

            let decision = supergraph_data.decide(Some(vec![]), query);
            insta::assert_snapshot!(decision, @r#"
            [NoChange]
            "#);
        }

        #[test]
        fn handles_multiple_non_nullable_fields() {
            let supergraph_data = build_supergraph_data(NON_NULLABLE_QUERY_SCHEMA);
            let query = "
                query {
                    user {
                        id
                    }
                    posts {
                        id
                    }
                }
            ";

            let decision = supergraph_data.decide(None, query);
            // Both fields should be removed, user being non-nullable triggers the flag
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["user", "posts"]
            Errors:   ["Unauthorized field or type @ user", "Unauthorized field or type @ posts"]
            "#);
        }

        #[test]
        fn nullable_mutation_field_when_type_unauthorized() {
            let supergraph_data = build_supergraph_data(NON_NULLABLE_MUTATION_SCHEMA);
            let mutation = "
                mutation {
                    deletePost(id: \"123\")
                }
            ";

            let decision = supergraph_data.decide(None, mutation);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["deletePost"]
            Errors:   ["Unauthorized field or type @ deletePost"]
            "#);
        }

        #[test]
        fn field_level_non_nullable_triggers_bubbling() {
            // Test that non-nullable fields with field-level auth (not type-level)
            // also correctly trigger null bubbling
            let schema = r#"
                type Query {
                    publicData: String
                    privateUser: User! @authenticated
                    optionalUser: User @authenticated
                }

                type User {
                    id: ID!
                    name: String
                }
            "#;

            let supergraph_data = build_supergraph_data(schema);
            let query = "
                query {
                    publicData
                    privateUser {
                        id
                        name
                    }
                    optionalUser {
                        id
                    }
                }
            ";

            let decision = supergraph_data.decide(None, query);
            // privateUser is non-nullable and unauthorized - should be marked as UnauthorizedNonNullable
            // optionalUser is nullable and unauthorized - should be marked as UnauthorizedNullable
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["privateUser", "optionalUser"]
            Errors:   ["Unauthorized field or type @ privateUser", "Unauthorized field or type @ optionalUser"]
            "#);
        }

        #[test]
        fn bubbling_stops_at_nearest_nullable_ancestor() {
            let schema = r#"
                type Query {
                    me: User
                    publicData: String
                }

                type User {
                    id: ID!
                    posts: Posts
                }

                type Posts {
                    title: String! @authenticated
                }
            "#;

            let supergraph_data = build_supergraph_data(schema);
            let query = "
                query {
                    me {
                        id
                        posts {
                            title
                        }
                    }
                    publicData
                }
            ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["me.posts.title", "me.posts"]
            Errors:   ["Unauthorized field or type @ me.posts.title"]
            "#);
        }
    }

    mod mutation_and_query_type_combined {
        use super::*;

        static BOTH_TYPES_AUTHENTICATED_SCHEMA: &str = r#"
            type Query @authenticated {
                publicPosts: [Post!]
                me: User
            }

            type Mutation @authenticated {
                createPost(title: String!): Post
            }

            type Post {
                id: ID!
                title: String
            }

            type User {
                id: ID!
                username: String
            }
        "#;

        #[test]
        fn removes_query_and_mutation_when_unauthenticated() {
            let supergraph_data = build_supergraph_data(BOTH_TYPES_AUTHENTICATED_SCHEMA);
            let query = "
                query {
                    publicPosts {
                        id
                    }
                }
            ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["publicPosts"]
            Errors:   ["Unauthorized field or type @ publicPosts"]
            "#);

            let mutation = "
                mutation {
                    createPost(title: \"Hello\") {
                        id
                    }
                }
            ";

            let decision = supergraph_data.decide(None, mutation);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["createPost"]
            Errors:   ["Unauthorized field or type @ createPost"]
            "#);
        }

        #[test]
        fn allows_both_query_and_mutation_when_authenticated() {
            let supergraph_data = build_supergraph_data(BOTH_TYPES_AUTHENTICATED_SCHEMA);
            let query = "
                query {
                    publicPosts {
                        id
                    }
                }
            ";

            let decision = supergraph_data.decide(Some(vec![]), query);
            insta::assert_snapshot!(decision, @r#"
            [NoChange]
            "#);

            let mutation = "
                mutation {
                    createPost(title: \"Hello\") {
                        id
                    }
                }
            ";

            let decision = supergraph_data.decide(Some(vec![]), mutation);
            insta::assert_snapshot!(decision, @r#"
            [NoChange]
            "#);
        }
    }

    mod combined_with_scopes {
        use super::*;

        static COMBINED_SCHEMA: &str = r#"
            type Query {
                publicPosts: [Post!]
                adminPanel: AdminPanel @authenticated @requiresScopes(scopes: [["admin"]])
            }

            type Post {
                id: ID!
                title: String
                content: String @requiresScopes(scopes: [["read:content"]])
            }

            type AdminPanel @authenticated {
                users: [User!] @requiresScopes(scopes: [["read:users"]])
                settings: Settings
            }

            type User {
                id: ID!
                username: String
            }

            type Settings {
                theme: String
            }
        "#;

        #[test]
        fn removes_field_without_authentication() {
            let supergraph_data = build_supergraph_data(COMBINED_SCHEMA);
            let query = "
                query {
                    publicPosts {
                        id
                        title
                    }
                    adminPanel {
                        settings {
                            theme
                        }
                    }
                }
            ";

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["adminPanel"]
            Errors:   ["Unauthorized field or type @ adminPanel"]
            "#);
        }

        #[test]
        fn removes_field_with_authentication_but_without_scope() {
            let supergraph_data = build_supergraph_data(COMBINED_SCHEMA);
            let query = "
                query {
                    publicPosts {
                        id
                    }
                    adminPanel {
                        settings {
                            theme
                        }
                    }
                }
            ";

            let decision = supergraph_data.decide(Some(vec![]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["adminPanel"]
            Errors:   ["Unauthorized field or type @ adminPanel"]
            "#);
        }

        #[test]
        fn allows_field_with_authentication_and_scope() {
            let supergraph_data = build_supergraph_data(COMBINED_SCHEMA);
            let query = "
                query {
                    publicPosts {
                        id
                    }
                    adminPanel {
                        settings {
                            theme
                        }
                    }
                }
            ";

            let decision = supergraph_data.decide(Some(vec!["admin"]), query);
            insta::assert_snapshot!(decision, @r#"
            [NoChange]
            "#);
        }

        #[test]
        fn removes_nested_field_without_scope_but_keeps_authenticated_parent() {
            let supergraph_data = build_supergraph_data(COMBINED_SCHEMA);
            let query = "
                query {
                    adminPanel {
                        users {
                            id
                        }
                        settings {
                            theme
                        }
                    }
                }
            ";

            let decision = supergraph_data.decide(Some(vec!["admin"]), query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["adminPanel.users"]
            Errors:   ["Unauthorized field or type @ adminPanel.users"]
            "#);
        }

        #[test]
        fn allows_nested_field_with_all_required_scopes() {
            let supergraph_data = build_supergraph_data(COMBINED_SCHEMA);
            let query = "
                query {
                    adminPanel {
                        users {
                            id
                            username
                        }
                        settings {
                            theme
                        }
                    }
                }
            ";

            let decision = supergraph_data.decide(Some(vec!["admin", "read:users"]), query);
            insta::assert_snapshot!(decision, @r#"
            [NoChange]
            "#);
        }
    }

    mod with_variables {
        use super::*;

        #[test]
        fn removes_unused_variables_when_authenticated_field_removed() {
            let supergraph_data = build_supergraph_data(AUTHENTICATED_SCHEMA);
            let query = r#"
                query($name: String!) {
                    publicPosts {
                        id
                    }
                    profile {
                        name
                    }
                }
            "#;

            let decision = supergraph_data.decide(None, query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["profile"]
            Errors:   ["Unauthorized field or type @ profile"]
            "#);
        }
    }
}

#[cfg(test)]
mod policy_directive {
    use super::*;

    static POLICY_SCHEMA: &str = r#"
        type Query {
          publicPosts: [Post!]
          profile: Profile @policy(policies: [["read_profile"]])
          billing: Billing
          audit: AuditLog @policy(policies: [["admin"], ["auditor", "compliance"]])
          secret: String @authenticated @policy(policies: [["read_secret"]])
          secretVault: Vault
        }

        type Mutation @policy(policies: [["admin_mutation"]]) {
          createPost(title: String!): Post @policy(policies: [["create_post"]])
          ping: String
        }

        type Post {
          id: ID!
          title: String
          secretNotes: String @policy(policies: [["read_notes"]])
        }

        type Profile {
          name: String
          email: String @policy(policies: [["read_email"]])
        }

        type Billing @policy(policies: [["read_billing"]]) {
          plan: String
        }

        type AuditLog {
          entries: [String!]
        }

        scalar Vault @policy(policies: [["read_vault"]])
    "#;

    #[test]
    fn denies_policy_protected_field_when_nothing_is_granted() {
        let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

        let decision = supergraph_data.decide_with_policies(
            None,
            &[],
            "{ publicPosts { id } profile { name } }",
        );
        insta::assert_snapshot!(decision, @r#"
        [Modified]
        Rejected: ["profile"]
        Errors:   ["Unauthorized field or type @ profile"]
        "#);
    }

    #[test]
    fn allows_policy_protected_field_when_policy_is_granted() {
        let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

        let decision = supergraph_data.decide_with_policies(
            None,
            &["read_profile"],
            "{ publicPosts { id } profile { name } }",
        );
        insta::assert_snapshot!(decision, @"[NoChange]");
    }

    #[test]
    fn denies_nested_policy_protected_field_while_keeping_its_parent() {
        let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

        let decision = supergraph_data.decide_with_policies(
            None,
            &["read_profile"],
            "{ profile { name email } }",
        );
        insta::assert_snapshot!(decision, @r#"
        [Modified]
        Rejected: ["profile.email"]
        Errors:   ["Unauthorized field or type @ profile.email"]
        "#);
    }

    #[test]
    fn denies_field_whose_output_type_carries_a_policy() {
        let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

        let decision = supergraph_data.decide_with_policies(None, &[], "{ billing { plan } }");
        insta::assert_snapshot!(decision, @r#"
        [Modified]
        Rejected: ["billing"]
        Errors:   ["Unauthorized field or type @ billing"]
        "#);
    }

    #[test]
    fn allows_field_whose_output_type_carries_a_granted_policy() {
        let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

        let decision =
            supergraph_data.decide_with_policies(None, &["read_billing"], "{ billing { plan } }");
        insta::assert_snapshot!(decision, @"[NoChange]");
    }

    /// `@policy` declared on a custom scalar type itself (not on the field returning it) still gates access
    #[test]
    fn denies_field_whose_output_type_is_a_policy_protected_scalar() {
        let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

        let decision = supergraph_data.decide_with_policies(None, &[], "{ secretVault }");
        insta::assert_snapshot!(decision, @r#"
        [Modified]
        Rejected: ["secretVault"]
        Errors:   ["Unauthorized field or type @ secretVault"]
        "#);

        let decision =
            supergraph_data.decide_with_policies(None, &["read_vault"], "{ secretVault }");
        insta::assert_snapshot!(decision, @"[NoChange]");
    }

    /// `@policy`-protected field nested inside a list (`publicPosts: [Post!]`) is filtered the same way it would
    /// be for a single object
    #[test]
    fn filters_policy_protected_field_through_a_list() {
        let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

        let decision =
            supergraph_data.decide_with_policies(None, &[], "{ publicPosts { id secretNotes } }");
        insta::assert_snapshot!(decision, @r#"
        [Modified]
        Rejected: ["publicPosts.secretNotes"]
        Errors:   ["Unauthorized field or type @ publicPosts.secretNotes"]
        "#);

        let decision = supergraph_data.decide_with_policies(
            None,
            &["read_notes"],
            "{ publicPosts { id secretNotes } }",
        );
        insta::assert_snapshot!(decision, @"[NoChange]");
    }

    /// the response key used for the error path (and for null-bubbling) is the alias
    #[test]
    fn denies_aliased_policy_protected_field_under_its_alias() {
        let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

        let decision =
            supergraph_data.decide_with_policies(None, &[], "{ myProfile: profile { name } }");
        insta::assert_snapshot!(decision, @r#"
        [Modified]
        Rejected: ["myProfile"]
        Errors:   ["Unauthorized field or type @ myProfile"]
        "#);

        let decision = supergraph_data.decide_with_policies(
            None,
            &["read_profile"],
            "{ myProfile: profile { name } }",
        );
        insta::assert_snapshot!(decision, @"[NoChange]");
    }

    /// `@policy` on the `Mutation` type itself gates *every* field under it
    #[test]
    fn denies_every_mutation_field_when_the_mutation_type_policy_is_unmet() {
        let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

        let decision = supergraph_data.decide_with_policies(
            None,
            &[],
            "mutation { createPost(title: \"hi\") { id } ping }",
        );
        insta::assert_snapshot!(decision, @r#"
        [Modified]
        Rejected: ["createPost", "ping"]
        Errors:   ["Unauthorized field or type @ createPost", "Unauthorized field or type @ ping"]
        "#);
    }

    /// Granting the mutation-type policy alone isn't enough - `createPost`
    /// still carries its own, separate field-level policy that must also be
    /// satisfied, while `ping` (no field-level policy of its own) is freed up.
    #[test]
    fn requires_both_mutation_type_and_field_policy_for_a_gated_mutation_field() {
        let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

        let decision = supergraph_data.decide_with_policies(
            None,
            &["admin_mutation"],
            "mutation { createPost(title: \"hi\") { id } ping }",
        );
        insta::assert_snapshot!(decision, @r#"
        [Modified]
        Rejected: ["createPost"]
        Errors:   ["Unauthorized field or type @ createPost"]
        "#);

        let decision = supergraph_data.decide_with_policies(
            None,
            &["admin_mutation", "create_post"],
            "mutation { createPost(title: \"hi\") { id } ping }",
        );
        insta::assert_snapshot!(decision, @"[NoChange]");
    }

    /// `[["admin"], ["auditor", "compliance"]]` is an OR of ANDs: either "admin"
    /// alone, or both "auditor" and "compliance".
    #[test]
    fn treats_policy_groups_as_or_of_ands() {
        let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

        let granted_admin =
            supergraph_data.decide_with_policies(None, &["admin"], "{ audit { entries } }");
        insta::assert_snapshot!(granted_admin, @"[NoChange]");

        let granted_both = supergraph_data.decide_with_policies(
            None,
            &["auditor", "compliance"],
            "{ audit { entries } }",
        );
        insta::assert_snapshot!(granted_both, @"[NoChange]");

        let granted_partial =
            supergraph_data.decide_with_policies(None, &["auditor"], "{ audit { entries } }");
        insta::assert_snapshot!(granted_partial, @r#"
        [Modified]
        Rejected: ["audit"]
        Errors:   ["Unauthorized field or type @ audit"]
        "#);
    }

    /// a field-level OR-of-ANDs combined with a type-level policy on the field's output type.
    mod or_and {
        use super::*;

        static SCHEMA: &str = r#"
            type Query {
              customer: User @policy(policies: [["read_user", "internal"], ["admin"]])
            }

            type User @policy(policies: [["read_user"]]) {
              id: ID
            }
        "#;

        #[test]
        fn denies_when_nothing_is_granted() {
            let supergraph_data = build_supergraph_data(SCHEMA);
            let decision = supergraph_data.decide_with_policies(None, &[], "{ customer { id } }");
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["customer"]
            Errors:   ["Unauthorized field or type @ customer"]
            "#);
        }

        #[test]
        fn allows_when_the_first_and_group_plus_the_type_policy_are_granted() {
            let supergraph_data = build_supergraph_data(SCHEMA);
            let decision = supergraph_data.decide_with_policies(
                None,
                &["read_user", "internal"],
                "{ customer { id } }",
            );
            insta::assert_snapshot!(decision, @"[NoChange]");
        }

        /// `read_user` alone satisfies the *type*-level policy on `User`, but
        /// neither of the field's own OR groups (`read_user`+`internal`, or
        /// `admin` alone) - field-level and type-level checks are independent
        /// ANDs, so this still denies.
        #[test]
        fn denies_when_only_the_type_policy_is_granted() {
            let supergraph_data = build_supergraph_data(SCHEMA);
            let decision =
                supergraph_data.decide_with_policies(None, &["read_user"], "{ customer { id } }");
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["customer"]
            Errors:   ["Unauthorized field or type @ customer"]
            "#);
        }

        /// The second OR group (`admin` alone) plus the type policy (`read_user`).
        #[test]
        fn allows_when_the_second_and_group_plus_the_type_policy_are_granted() {
            let supergraph_data = build_supergraph_data(SCHEMA);
            let decision = supergraph_data.decide_with_policies(
                None,
                &["admin", "read_user"],
                "{ customer { id } }",
            );
            insta::assert_snapshot!(decision, @"[NoChange]");
        }
    }

    /// `@policy` is independent of `@authenticated`: both must be satisfied when
    /// they sit on the same field.
    #[test]
    fn requires_both_authentication_and_policy_when_combined() {
        let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

        let policy_only =
            supergraph_data.decide_with_policies(None, &["read_secret"], "{ secret }");
        insta::assert_snapshot!(policy_only, @r#"
        [Modified]
        Rejected: ["secret"]
        Errors:   ["Unauthorized field or type @ secret"]
        "#);

        let authenticated_only =
            supergraph_data.decide_with_policies(Some(vec![]), &[], "{ secret }");
        insta::assert_snapshot!(authenticated_only, @r#"
        [Modified]
        Rejected: ["secret"]
        Errors:   ["Unauthorized field or type @ secret"]
        "#);

        let both =
            supergraph_data.decide_with_policies(Some(vec![]), &["read_secret"], "{ secret }");
        insta::assert_snapshot!(both, @"[NoChange]");
    }

    /// Unknown policies are ignored rather than granting anything.
    #[test]
    fn ignores_policies_that_are_not_declared_in_the_schema() {
        let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

        let decision =
            supergraph_data.decide_with_policies(None, &["not_a_policy"], "{ profile { name } }");
        insta::assert_snapshot!(decision, @r#"
        [Modified]
        Rejected: ["profile"]
        Errors:   ["Unauthorized field or type @ profile"]
        "#);
    }

    mod required_policies {
        use super::*;

        #[test]
        fn collects_nothing_for_an_operation_without_policies() {
            let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

            assert!(supergraph_data
                .required_policies("{ publicPosts { id } }")
                .is_empty());
        }

        #[test]
        fn collects_policies_from_fields_and_output_types() {
            let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

            insta::assert_debug_snapshot!(
                supergraph_data.required_policies("{ profile { name email } billing { plan } }"),
                @r#"
            [
                "read_billing",
                "read_email",
                "read_profile",
            ]
            "#
            );
        }

        /// Every policy of an OR group is reported, the decision of which
        /// combination is enough belongs to enforcement.
        #[test]
        fn collects_every_policy_of_an_or_group() {
            let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

            insta::assert_debug_snapshot!(
                supergraph_data.required_policies("{ audit { entries } }"),
                @r#"
            [
                "admin",
                "auditor",
                "compliance",
            ]
            "#
            );
        }

        /// Fields excluded by `@skip`/`@include` must not drag their policies in.
        #[test]
        fn ignores_fields_excluded_by_skip() {
            let supergraph_data = build_supergraph_data(POLICY_SCHEMA);

            assert!(supergraph_data
                .required_policies("{ publicPosts { id } profile @skip(if: true) { name } }")
                .is_empty());
        }
    }

    mod abstract_types {
        use super::*;

        static POLICY_UNION_SCHEMA: &str = r#"
            type Query {
              media: Media!
            }

            union Media = Book | Movie

            type Book @policy(policies: [["read_book"]]) {
              author: String
            }

            type Movie @policy(policies: [["read_movie"]]) {
              director: String
            }
        "#;

        #[test]
        fn union_members_with_policy_are_authorized_independently() {
            let supergraph_data = build_supergraph_data(POLICY_UNION_SCHEMA);
            let query = "
              { media { ... on Book { author } ... on Movie { director } } }
            ";

            let decision = supergraph_data.decide_with_policies(None, &["read_book"], query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["media.<Movie>.director"]
            Errors:   ["Unauthorized field or type @ media"]
            "#);

            let decision = supergraph_data.decide_with_policies(None, &["read_movie"], query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["media.<Book>.author"]
            Errors:   ["Unauthorized field or type @ media"]
            "#);

            let decision =
                supergraph_data.decide_with_policies(None, &["read_book", "read_movie"], query);
            insta::assert_snapshot!(decision, @"[NoChange]");
        }

        /// `Book` and `Movie` both expose `title` under this response key. This is
        /// the exact scenario that used to collapse both fragments into one
        /// null-bubbling trie entry and wipe out an already-authorized member.
        #[test]
        fn shared_field_name_across_union_members_with_policy_is_authorized_independently() {
            let supergraph_data = build_supergraph_data(
                r#"
                type Query {
                  media: Media!
                }

                union Media = Book | Movie

                type Book @policy(policies: [["read_book"]]) {
                  title: String
                }

                type Movie @policy(policies: [["read_movie"]]) {
                  title: String
                }
                "#,
            );
            let query = "
              { media { ... on Book { title } ... on Movie { title } } }
            ";

            let decision = supergraph_data.decide_with_policies(None, &["read_book"], query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["media.<Movie>.title"]
            Errors:   ["Unauthorized field or type @ media"]
            "#);
        }

        static POLICY_INTERFACE_SCHEMA: &str = r#"
            type Query {
              itf: Node!
            }

            interface Node {
              id: ID!
            }

            type Post implements Node @policy(policies: [["read_post"]]) {
              id: ID!
              title: String
            }

            type Comment implements Node @policy(policies: [["read_comment"]]) {
              id: ID!
              body: String
            }
        "#;

        /// Same independence check, through an interface's concrete-type fragments
        /// instead of a union's members.
        #[test]
        fn interface_implementors_with_policy_are_authorized_independently() {
            let supergraph_data = build_supergraph_data(POLICY_INTERFACE_SCHEMA);
            let query = "
              { itf { ... on Post { title } ... on Comment { body } } }
            ";

            let decision = supergraph_data.decide_with_policies(None, &["read_post"], query);
            insta::assert_snapshot!(decision, @r#"
            [Modified]
            Rejected: ["itf.<Comment>.body"]
            Errors:   ["Unauthorized field or type @ itf"]
            "#);

            let decision =
                supergraph_data.decide_with_policies(None, &["read_post", "read_comment"], query);
            insta::assert_snapshot!(decision, @"[NoChange]");
        }
    }
}

/// Composition (both Apollo's and The Guild's) accepts `@requiresScopes(scopes: [[]])` and
/// `@requiresScopes(scopes: [])` and keeps them in the supergraph
#[cfg(test)]
mod empty_scope_groups {
    use super::*;

    #[test]
    fn empty_and_group_on_field_requires_nothing() {
        let supergraph_data = build_supergraph_data(
            r#"
            type Query {
              open: String @requiresScopes(scopes: [[]])
            }
        "#,
        );

        let decision = supergraph_data.decide(None, "{ open }");
        insta::assert_snapshot!(decision, @"[NoChange]");
    }

    #[test]
    fn empty_or_list_on_field_requires_nothing() {
        let supergraph_data = build_supergraph_data(
            r#"
            type Query {
              open: String @requiresScopes(scopes: [])
            }
        "#,
        );

        let decision = supergraph_data.decide(None, "{ open }");
        insta::assert_snapshot!(decision, @"[NoChange]");
    }

    #[test]
    fn empty_and_group_on_type_requires_nothing() {
        let supergraph_data = build_supergraph_data(
            r#"
            type Query {
              user: User
            }

            type User @requiresScopes(scopes: [[]]) {
              id: ID!
            }
        "#,
        );

        let decision = supergraph_data.decide(None, "{ user { id } }");
        insta::assert_snapshot!(decision, @"[NoChange]");
    }

    /// An empty AND group next to a non-empty one still satisfies the OR.
    #[test]
    fn empty_and_group_satisfies_or_with_other_groups() {
        let supergraph_data = build_supergraph_data(
            r#"
            type Query {
              open: String @requiresScopes(scopes: [[], ["admin"]])
            }
        "#,
        );

        let decision = supergraph_data.decide(Some(vec![]), "{ open }");
        insta::assert_snapshot!(decision, @"[NoChange]");
    }

    #[test]
    fn empty_and_group_in_policy_requires_nothing() {
        let supergraph_data = build_supergraph_data(
            r#"
            type Query {
              open: String @policy(policies: [[]])
            }
        "#,
        );

        let decision = supergraph_data.decide_with_policies(None, &[], "{ open }");
        insta::assert_snapshot!(decision, @"[NoChange]");
    }

    #[test]
    fn empty_or_list_in_policy_requires_nothing() {
        let supergraph_data = build_supergraph_data(
            r#"
            type Query {
              open: String @policy(policies: [])
            }
        "#,
        );

        let decision = supergraph_data.decide_with_policies(None, &[], "{ open }");
        insta::assert_snapshot!(decision, @"[NoChange]");
    }
}

/// What the walk over the parse does that normalization used to: one error for a field written
/// twice, nested fragments folded to the most specific type, and a fragment on an interface
/// standing for each of its object types (the writer checks objects by their own type)
#[test]
fn walk_over_parse_dedupes_folds_and_expands_fragments() {
    let data = build_supergraph_data(
        r#"
        type Query { media: Media node: Media }
        interface Media { id: ID title: String @requiresScopes(scopes: [["title"]]) }
        type Book implements Media { id: ID title: String @requiresScopes(scopes: [["title"]]) }
        type Movie implements Media { id: ID title: String @requiresScopes(scopes: [["title"]]) }
        "#,
    );
    let query = "{ media { id title title } node { ... on Media { ... on Book { title } } } }";
    let payload = data.normalize(query);
    let variables = Default::default();
    let output = filter_unauthorized(
        &payload,
        &data.auth_metadata,
        &data.schema_metadata,
        &variables,
        &UserAuthContext::from_jwt(&JwtRequestDetails::Unauthenticated, &data.auth_metadata),
        true,
    )
    .unwrap()
    .expect("title is denied");
    let errors: Vec<_> = output
        .errors
        .iter()
        .map(|e| e.extensions.affected_path.clone().unwrap_or_default())
        .collect();
    assert_eq!(errors, ["media.title", "node.title"]);
    let mut paths: Vec<String> = output
        .rejected_paths
        .iter()
        .map(|p| {
            p.iter()
                .map(|s| match s {
                    crate::executor::operation_filter::PathSegment::Field(f) => f.to_string(),
                    crate::executor::operation_filter::PathSegment::Fragment(t) => format!("<{t}>"),
                })
                .collect::<Vec<_>>()
                .join(".")
        })
        .collect();
    paths.sort();
    paths.dedup();
    // `node` keeps going with nothing left in it, only `title` is null
    assert_eq!(paths, ["media.title", "node.<Book>.title"]);
}

#[test]
fn walk_over_parse_expands_a_fragment_on_an_interface() {
    let data = build_supergraph_data(
        r#"
        type Query { search: Result }
        union Result = Book | Movie
        interface Media { title: String @requiresScopes(scopes: [["title"]]) }
        type Book implements Media { id: ID title: String @requiresScopes(scopes: [["title"]]) }
        type Movie implements Media { id: ID title: String @requiresScopes(scopes: [["title"]]) }
        "#,
    );
    let payload = data.normalize("{ search { ... on Book { id } ... on Media { title } } }");
    let variables = Default::default();
    let output = filter_unauthorized(
        &payload,
        &data.auth_metadata,
        &data.schema_metadata,
        &variables,
        &UserAuthContext::from_jwt(&JwtRequestDetails::Unauthenticated, &data.auth_metadata),
        true,
    )
    .unwrap()
    .expect("title is denied");
    let mut paths: Vec<String> = output
        .rejected_paths
        .iter()
        .map(|p| format!("{p:?}"))
        .collect();
    paths.sort();
    assert_eq!(
        paths,
        [
            r#"[Field("search"), Fragment("Book"), Field("title")]"#,
            r#"[Field("search"), Fragment("Movie"), Field("title")]"#,
        ]
    );
}

/// An interface without the rules its implementations have, as in supergraphs composed before
/// composition copied them, or written by hand
mod interface_without_the_rules_of_its_implementations {
    use super::*;

    static SCHEMA: &str = r#"
        type Query {
          node: Node
          nodes: [[Node]]
          named: Named
          search: [Result]
          doc: Doc
        }

        interface Node {
          id: ID!
          secret: String
          scoped: String
          ruled: String
          child: Node
        }

        interface Named implements Node {
          id: ID!
          secret: String
          scoped: String
          ruled: String
          child: Node
          name: String
        }

        type Doc implements Node & Named {
          id: ID!
          secret: String @authenticated
          scoped: String @requiresScopes(scopes: [["a"], ["b"]])
          ruled: String @policy(policies: [["p"]])
          child: Node
          name: String
        }

        type Img implements Node {
          id: ID!
          secret: String
          scoped: String @requiresScopes(scopes: [["c"]])
          ruled: String @policy(policies: [["q"]])
          child: Img
        }

        union Result = Doc | Img
    "#;

    /// `Post` and `Draft` have a rule on the type
    static TYPE_RULES_SCHEMA: &str = r#"
        type Query {
          entry: Entry
          entries: [Entry]
          strict: Entry!
        }

        interface Entry {
          id: ID!
          title: String
        }

        type Post implements Entry @requiresScopes(scopes: [["post"]]) {
          id: ID!
          title: String
          body: String
        }

        type Draft implements Entry @requiresScopes(scopes: [["draft"]]) {
          id: ID!
          title: String
          notes: String
        }

        type Page implements Entry {
          id: ID!
          title: String
        }
    "#;

    fn rejected(
        data: &SupergraphTestData,
        scopes: Option<Vec<&str>>,
        query: &'static str,
    ) -> Vec<String> {
        match data.decide(scopes, query) {
            AuthorizationDecision::NoChange => vec![],
            AuthorizationDecision::Modified {
                mut rejected,
                errors,
            } => {
                // the types of an interface come in no fixed order
                rejected.sort();
                assert!(!errors.is_empty(), "{query}");
                rejected
            }
        }
    }

    #[test]
    fn a_field_through_the_interface_needs_what_the_objects_field_does() {
        let data = build_supergraph_data(SCHEMA);
        for (query, denied) in [
            ("{ node { id secret } }", "node.secret"),
            ("{ node { id s: secret } }", "node.s"),
            ("{ nodes { id secret } }", "nodes.secret"),
            (
                "{ node { child { child { secret } } } }",
                "node.child.child.secret",
            ),
            ("{ node { ... on Node { secret } } }", "node.secret"),
            (
                "{ node { ...F } } fragment F on Node { secret }",
                "node.secret",
            ),
            ("{ node { ... @defer { secret } } }", "node.secret"),
            // through an interface that implements the interface
            ("{ named { secret } }", "named.secret"),
            // by object type, as before
            (
                "{ search { ... on Node { secret } } }",
                "search.<Doc>.secret",
            ),
            ("{ node { ... on Named { secret } } }", "node.<Doc>.secret"),
            ("{ named { ... on Node { secret } } }", "named.<Doc>.secret"),
            ("{ node { ... on Doc { secret } } }", "node.<Doc>.secret"),
            ("{ doc { ... on Node { secret } } }", "doc.secret"),
        ] {
            assert_eq!(rejected(&data, None, query), [denied], "{query}");
            assert!(rejected(&data, Some(vec![]), query).is_empty(), "{query}");
        }
    }

    #[test]
    fn what_no_implementation_protects_stays_open() {
        let data = build_supergraph_data(SCHEMA);
        for query in [
            "{ node { __typename id child { id } } }",
            "{ node { ... on Img { secret } } }",
            "{ search { __typename ... on Node { id } } }",
        ] {
            assert!(rejected(&data, None, query).is_empty(), "{query}");
        }
    }

    /// `Img`'s own copy is open, so it's still answered for an `Img`
    #[test]
    fn a_denied_interface_field_keeps_the_fragment_of_an_open_type() {
        let data = build_supergraph_data(SCHEMA);
        let query = "{ node { ... on Node { secret } ... on Img { secret } } }";
        assert_eq!(
            rejected(&data, None, query),
            // every type of `Node` but `Img`
            ["node.<Doc>.secret", "node.<Named>.secret"]
        );
    }

    #[test]
    fn scopes_of_every_implementation_are_needed() {
        let data = build_supergraph_data(SCHEMA);
        let query = "{ node { scoped } }";
        for scopes in [vec![], vec!["a"], vec!["c"], vec!["a", "b"]] {
            assert_eq!(rejected(&data, Some(scopes), query), ["node.scoped"]);
        }
        for scopes in [vec!["a", "c"], vec!["b", "c"]] {
            assert!(rejected(&data, Some(scopes), query).is_empty());
        }
        // one type's are enough where only that type is asked for
        let query = "{ named { scoped } }";
        assert!(rejected(&data, Some(vec!["b"]), query).is_empty());
    }

    #[test]
    fn policies_of_every_implementation_are_needed_and_asked_for() {
        let data = build_supergraph_data(SCHEMA);
        let query = "{ node { ruled } }";
        assert_eq!(data.required_policies(query), ["p", "q"]);
        for (granted, open) in [(&["p"][..], false), (&["q"], false), (&["p", "q"], true)] {
            let decision = data.decide_with_policies(None, granted, query);
            assert_eq!(
                matches!(decision, AuthorizationDecision::NoChange),
                open,
                "{granted:?}"
            );
        }
    }

    #[test]
    fn a_field_through_the_interface_needs_what_the_object_type_does() {
        let data = build_supergraph_data(TYPE_RULES_SCHEMA);
        for scopes in [None, Some(vec!["post"]), Some(vec!["draft"])] {
            let query = "{ entry { title } }";
            assert_eq!(rejected(&data, scopes.clone(), query), ["entry.title"]);
            let query = "{ entries { title } }";
            assert_eq!(rejected(&data, scopes.clone(), query), ["entries.title"]);
            // `id` is non-null, so its parent goes
            let query = "{ entry { id } }";
            assert_eq!(rejected(&data, scopes, query), ["entry", "entry.id"]);
        }
        let both = Some(vec!["post", "draft"]);
        assert!(rejected(&data, both, "{ entry { id title } }").is_empty());
    }

    /// The rule is on the interface's fields and not on the interface: a client that may read
    /// one of the types gets it, and `__typename` stays open like on a union
    #[test]
    fn a_type_rule_leaves_the_other_types_and_typename_open() {
        let data = build_supergraph_data(TYPE_RULES_SCHEMA);
        let query = "{ strict { __typename ... on Post { body } ... on Draft { notes } } }";
        let post = Some(vec!["post"]);
        assert_eq!(rejected(&data, post, query), ["strict.<Draft>.notes"]);
        assert!(rejected(
            &data,
            None,
            "{ entry { __typename ... on Page { title } } }"
        )
        .is_empty());
    }

    /// Nothing is added where the interface requires it already, on the field or on the type
    #[test]
    fn composed_rules_stay_as_they_are() {
        let data = build_supergraph_data(
            r#"
            type Query { a: A b: B }

            interface A {
              x: String @requiresScopes(scopes: [["a", "c"], ["b", "c"]])
              y: String @authenticated
              z: String @policy(policies: [["p", "q"]])
            }
            type A1 implements A {
              x: String @requiresScopes(scopes: [["a"], ["b"]])
              y: String @authenticated
              z: String @policy(policies: [["p"]])
            }
            type A2 implements A {
              x: String @requiresScopes(scopes: [["c"]])
              y: String
              z: String @policy(policies: [["q"]])
            }

            interface B @requiresScopes(scopes: [["a", "b"]]) { x: String y: String }
            type B1 implements B @requiresScopes(scopes: [["a"]]) { x: String y: String }
            type B2 implements B @requiresScopes(scopes: [["b"]]) { x: String y: String @authenticated }
            "#,
        );
        let rules = &data.auth_metadata.field_rules;
        assert!(!rules.contains_key("B"));
        let rule = |field: &str| &rules["A"][field];
        assert_eq!(rules["A"].len(), 3);
        assert_eq!(
            (rule("x").scopes.len(), rule("x").scopes[0].0.len()),
            (1, 2)
        );
        assert!(rule("x").policies.is_empty());
        assert!(rule("y").authenticated && rule("y").scopes.is_empty());
        assert!(!rule("z").authenticated && rule("z").policies.len() == 1);
    }

    /// Written out as one list of groups, 200 choices of two would be 2^200 of them
    #[test]
    fn many_implementations_with_a_choice_of_scopes() {
        let mut sdl = "type Query { node: Node }\ninterface Node { x: String }\n".to_string();
        for i in 0..200 {
            sdl += &format!(
                "type T{i} implements Node {{ x: String @requiresScopes(scopes: [[\"a{i}\"], [\"b{i}\"]]) }}\n"
            );
        }
        let data = build_supergraph_data(&sdl);
        let names: Vec<String> = (0..200)
            .map(|i| format!("{}{i}", if i % 2 == 0 { "a" } else { "b" }))
            .collect();
        let all: Vec<&str> = names.iter().map(String::as_str).collect();
        let query = "{ node { x } }";
        assert_eq!(rejected(&data, Some(all[1..].to_vec()), query), ["node.x"]);
        assert!(rejected(&data, Some(all), query).is_empty());
    }

    /// An `@inaccessible` object isn't in the public schema, only `@join__implements` names it.
    /// Composition counts it too.
    #[test]
    fn an_implementation_the_public_schema_leaves_out_counts() {
        let data = build_supergraph_data(
            r#"
            directive @inaccessible on OBJECT
            directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT
            enum join__Graph { A }
            type Query { node: Node }
            interface Node { x: String }
            type Open implements Node @join__implements(graph: A, interface: "Node") { x: String }
            type Hidden implements Node @join__implements(graph: A, interface: "Node") @inaccessible {
              x: String @authenticated
            }
            "#,
        );
        assert!(!data.schema_metadata.is_object_type("Hidden"));
        assert_eq!(rejected(&data, None, "{ node { x } }"), ["node.x"]);
    }

    /// The other way around isn't covered: a rule only the interface has doesn't apply to
    /// `... on Object`
    #[test]
    fn a_rule_only_the_interface_has_stays_off_its_implementations() {
        let data = build_supergraph_data(
            r#"
            type Query { node: Node }
            interface Node { x: String @authenticated }
            type Doc implements Node { x: String }
            "#,
        );
        assert_eq!(rejected(&data, None, "{ node { x } }"), ["node.x"]);
        assert!(rejected(&data, None, "{ node { ... on Doc { x } } }").is_empty());
    }
}

/// `type_has_any_auth` is worked out for all types at once, walking back from the ones with
/// rules. Checked here against looking for a rule from each type on its own, on random schemas
/// with cycles, interfaces of interfaces, unions and types nothing leads to.
#[test]
fn types_that_lead_to_a_rule_are_found_from_the_rules() {
    fn leads_to_a_rule<'a>(
        data: &'a SupergraphTestData,
        name: &'a str,
        seen: &mut std::collections::HashSet<&'a str>,
    ) -> bool {
        let rules = &data.auth_metadata;
        if rules.type_rules.contains_key(name) || rules.field_rules.contains_key(name) {
            return true;
        }
        let schema = &data.schema_metadata;
        let fields = schema.get_type_fields(name).into_iter().flatten();
        let outputs = fields.map(|(_, field)| field.output_type_name);
        seen.insert(name)
            && outputs
                .chain(schema.possible_types.of(name))
                .any(|next| leads_to_a_rule(data, next, seen))
    }

    let mut seed = 7u64;
    let mut random = |below: usize| {
        seed = (seed.wrapping_mul(6364136223846793005)).wrapping_add(1442695040888963407);
        (seed >> 33) as usize % below
    };
    let (mut with, mut without) = (0, 0);
    for schema in 0..300 {
        // none, one or a few rules
        let mut rules = schema % 4;
        let mut rule = |left: usize| {
            if rules > 0 && random(left) < rules {
                rules -= 1;
                return " @authenticated";
            }
            ""
        };
        let on: Vec<(&str, &str)> = (0..12)
            .map(|i| match rule(12 - i) {
                "" => ("", ""),
                on if i % 2 == 0 => (on, ""),
                on => ("", on),
            })
            .collect();
        // O0 to O5 are objects, I6 to I8 interfaces, U9 and U10 unions, S11 a scalar
        let name = |i: usize| format!("{}{i}", ["O", "O", "I", "U"][i / 3]).replace("U11", "S11");
        let mut sdl = format!("type Query {{ q: {} }}\n", name(random(12)));
        for (i, (on_type, on_field)) in on.iter().enumerate() {
            let fields = format!(
                "{{ a: [{}]{on_field} b: {} c: String }}",
                name(random(12)),
                name(random(12))
            );
            sdl += &match i {
                0..=5 => format!(
                    "type O{i} implements I{}{on_type} {fields}\n",
                    6 + random(3)
                ),
                // I7 and I8 implement the one before
                6 => format!("interface I6{on_type} {fields}\n"),
                7 | 8 => format!("interface I{i} implements I{}{on_type} {fields}\n", i - 1),
                9 | 10 => format!("union U{i} = O{} | O{}\n", random(3), 3 + random(3)),
                _ => format!("scalar S11{on_type}\n"),
            };
        }
        let data = build_supergraph_data(&sdl);
        let found = &data.auth_metadata.type_has_any_auth;
        // an entry for every type, a missing one would count as `true`
        assert!(found.len() > 12);
        for (name, &has_auth) in found {
            let expected = leads_to_a_rule(&data, name, &mut Default::default());
            assert_eq!(has_auth, expected, "{name} in\n{sdl}");
            *if expected { &mut with } else { &mut without } += 1;
        }
    }
    assert!(
        with > 500 && without > 500,
        "{with} with, {without} without"
    );
}
