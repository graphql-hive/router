#[cfg(test)]
mod connectors_e2e_tests {
    use std::fs;

    use sonic_rs::{JsonContainerTrait, JsonValueTrait};

    fn json_scalar_as_string(v: &sonic_rs::Value) -> String {
        v.as_str()
            .map(str::to_string)
            .or_else(|| v.as_i64().map(|n| n.to_string()))
            .unwrap_or_else(|| v.to_string())
    }
    use tempfile::NamedTempFile;

    use crate::testkit::{wait_until_mock_matched, ClientResponseExt, TestRouter};

    fn supergraph_sdl_with_connector_base(base_url: &str) -> String {
        // Rover-style composed supergraph: connector metadata on schema + Query.post.
        format!(
            r#"schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.5", for: EXECUTION)
  @link(url: "https://specs.apollo.dev/connect/v0.3", for: EXECUTION)
  @join__directive(graphs: [PRODUCTS], name: "link", args: {{url: "https://specs.apollo.dev/connect/v0.2", import: ["@connect", "@source"]}})
  @join__directive(graphs: [PRODUCTS], name: "source", args: {{name: "api", http: {{baseURL: "{base_url}"}}}})
{{
  query: Query
}}

directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION

directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean, overrideLabel: String, contextArguments: [join__ContextArgument!]) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

directive @join__graph(name: String!, url: String!) on ENUM_VALUE

directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

input join__ContextArgument {{
  name: String!
  type: String!
  context: String!
  selection: join__FieldValue!
}}

scalar join__DirectiveArguments

scalar join__FieldSet

scalar join__FieldValue

enum join__Graph {{
  PRODUCTS @join__graph(name: "products", url: "http://127.0.0.1:9/graphql")
}}

scalar link__Import

enum link__Purpose {{
  SECURITY
  EXECUTION
}}

type Post
  @join__type(graph: PRODUCTS, key: "id")
{{
  id: ID!
  title: String
}}

type Query
  @join__type(graph: PRODUCTS)
{{
  post(id: ID!): Post @join__directive(graphs: [PRODUCTS], name: "connect", args: {{source: "api", http: {{GET: "/posts/{{$args.id}}"}}, selection: "id title", entity: true}})
}}
"#
        )
    }

    #[ntex::test]
    async fn connector_get_fetches_rest_and_maps_selection() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let mock_upstream = server
            .mock("GET", "/posts/1")
            .expect_at_least(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":1,"title":"Connector E2E"}"#)
            .create();

        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(
            &supergraph_path,
            supergraph_sdl_with_connector_base(&base_url),
        )
        .expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(r#"query { post(id: "1") { id title } }"#, None, None)
            .await;

        assert!(res.status().is_success(), "expected 200 from router");
        let body = res.json_body().await;
        assert!(body.get("errors").is_none(), "unexpected errors: {body:?}");
        let post = body
            .get("data")
            .expect("data")
            .get("post")
            .expect("data.post");
        assert_eq!(json_scalar_as_string(post.get("id").expect("id")), "1");
        assert_eq!(
            post.get("title").and_then(|v| v.as_str()),
            Some("Connector E2E")
        );

        wait_until_mock_matched(&mock_upstream)
            .await
            .expect("upstream GET /posts/1 should be called");
    }

    #[ntex::test]
    async fn connector_get_resolves_variables_for_url_args() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let mock_upstream = server
            .mock("GET", "/posts/42")
            .expect_at_least(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":42,"title":"Via var"}"#)
            .create();

        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(
            &supergraph_path,
            supergraph_sdl_with_connector_base(&base_url),
        )
        .expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"query ($id: ID!) { post(id: $id) { id title } }"#,
                Some(sonic_rs::json!({"id": "42"})),
                None,
            )
            .await;

        assert!(res.status().is_success());
        let body = res.json_body().await;
        let post = body
            .get("data")
            .expect("data")
            .get("post")
            .expect("data.post");
        assert_eq!(json_scalar_as_string(post.get("id").expect("id")), "42");

        wait_until_mock_matched(&mock_upstream)
            .await
            .expect("upstream GET /posts/42");
    }

    #[ntex::test]
    async fn connector_post_sends_json_body_and_maps_response() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let mock_upstream = server
            .mock("POST", "/posts")
            .expect_at_least(1)
            .with_status(201)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":101,"title":"From POST","body":"b"}"#)
            .create();

        let sdl = include_str!("../fixtures/connectors_create_post.supergraph.graphql")
            .replace("__BASE_URL__", &base_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(&supergraph_path, sdl).expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"mutation { createPost(title: "From POST", body: "b") { id title } }"#,
                None,
                None,
            )
            .await;

        assert!(res.status().is_success(), "expected 200 from router");
        let body = res.json_body().await;
        assert!(body.get("errors").is_none(), "unexpected errors: {body:?}");
        let post = body
            .get("data")
            .expect("data")
            .get("createPost")
            .expect("data.createPost");
        assert_eq!(json_scalar_as_string(post.get("id").expect("id")), "101");
        assert_eq!(
            post.get("title").and_then(|v| v.as_str()),
            Some("From POST")
        );

        wait_until_mock_matched(&mock_upstream)
            .await
            .expect("upstream POST /posts");
    }

    #[ntex::test]
    async fn connector_post_form_url_encodes_body_when_configured() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let mock_upstream = server
            .mock("POST", "/form")
            .expect_at_least(1)
            .match_header("content-type", "application/x-www-form-urlencoded")
            .with_status(201)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":7,"title":"Form+Title"}"#)
            .create();

        let sdl = include_str!("../fixtures/connectors_form_post.supergraph.graphql")
            .replace("__BASE_URL__", &base_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(&supergraph_path, sdl).expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"mutation { createFormPost(title: "Form Title") { id title } }"#,
                None,
                None,
            )
            .await;

        assert!(res.status().is_success(), "expected 200 from router");
        let body = res.json_body().await;
        assert!(body.get("errors").is_none(), "unexpected errors: {body:?}");
        let post = body
            .get("data")
            .expect("data")
            .get("createFormPost")
            .expect("data.createFormPost");
        assert_eq!(json_scalar_as_string(post.get("id").expect("id")), "7");

        wait_until_mock_matched(&mock_upstream)
            .await
            .expect("upstream POST /form");
    }

    #[ntex::test]
    async fn connector_put_sends_json_body_and_path_param() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let mock_upstream = server
            .mock("PUT", "/posts/99")
            .expect_at_least(1)
            .match_header("content-type", "application/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":99,"title":"Renamed"}"#)
            .create();

        let sdl = include_str!("../fixtures/connectors_put.supergraph.graphql")
            .replace("__BASE_URL__", &base_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(&supergraph_path, sdl).expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"mutation { updatePostTitle(id: "99", title: "Renamed") { id title } }"#,
                None,
                None,
            )
            .await;

        assert!(res.status().is_success());
        let body = res.json_body().await;
        assert!(body.get("errors").is_none(), "{body:?}");
        let post = body
            .get("data")
            .expect("data")
            .get("updatePostTitle")
            .expect("updatePostTitle");
        assert_eq!(json_scalar_as_string(post.get("id").expect("id")), "99");
        assert_eq!(post.get("title").and_then(|v| v.as_str()), Some("Renamed"));

        wait_until_mock_matched(&mock_upstream)
            .await
            .expect("upstream PUT /posts/99");
    }

    #[ntex::test]
    async fn connector_patch_uses_query_string_in_path_template() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let mock_upstream = server
            .mock("PATCH", "/posts/5?reason=renamed")
            .expect_at_least(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":5,"title":"Patched"}"#)
            .create();

        let sdl = include_str!("../fixtures/connectors_patch.supergraph.graphql")
            .replace("__BASE_URL__", &base_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(&supergraph_path, sdl).expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"mutation { patchPostTitle(id: "5", reason: "renamed") { id title } }"#,
                None,
                None,
            )
            .await;

        assert!(res.status().is_success());
        let body = res.json_body().await;
        assert!(body.get("errors").is_none(), "{body:?}");
        let post = body
            .get("data")
            .expect("data")
            .get("patchPostTitle")
            .expect("patchPostTitle");
        assert_eq!(json_scalar_as_string(post.get("id").expect("id")), "5");

        wait_until_mock_matched(&mock_upstream)
            .await
            .expect("upstream PATCH with query");
    }

    #[ntex::test]
    async fn connector_delete_calls_upstream_without_body() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let mock_upstream = server
            .mock("DELETE", "/posts/7")
            .expect_at_least(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":7,"title":"gone"}"#)
            .create();

        let sdl = include_str!("../fixtures/connectors_delete.supergraph.graphql")
            .replace("__BASE_URL__", &base_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(&supergraph_path, sdl).expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"mutation { removePost(id: "7") { id title } }"#,
                None,
                None,
            )
            .await;

        assert!(res.status().is_success());
        let body = res.json_body().await;
        assert!(body.get("errors").is_none(), "{body:?}");
        let post = body
            .get("data")
            .expect("data")
            .get("removePost")
            .expect("removePost");
        assert_eq!(json_scalar_as_string(post.get("id").expect("id")), "7");

        wait_until_mock_matched(&mock_upstream)
            .await
            .expect("upstream DELETE /posts/7");
    }

    #[ntex::test]
    async fn connector_get_sends_static_and_dynamic_headers() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let mock_upstream = server
            .mock("GET", "/secure/22")
            .expect_at_least(1)
            .match_header("authorization", "Bearer secret-token")
            .match_header("x-static", "fixed")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":22,"title":"Secure"}"#)
            .create();

        let sdl = include_str!("../fixtures/connectors_headers.supergraph.graphql")
            .replace("__BASE_URL__", &base_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(&supergraph_path, sdl).expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"query { securePost(id: "22", token: "secret-token") { id title } }"#,
                None,
                None,
            )
            .await;

        assert!(res.status().is_success());
        let body = res.json_body().await;
        assert!(body.get("errors").is_none(), "{body:?}");
        let post = body
            .get("data")
            .expect("data")
            .get("securePost")
            .expect("securePost");
        assert_eq!(json_scalar_as_string(post.get("id").expect("id")), "22");

        wait_until_mock_matched(&mock_upstream)
            .await
            .expect("upstream GET /secure/22 with headers");
    }

    #[ntex::test]
    async fn connector_get_merges_source_and_connect_query_params() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let mock_upstream = server
            .mock("GET", "/search?tenant=acme&q=hello&tag=rust")
            .expect_at_least(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":1,"title":"Found"}"#)
            .create();

        let sdl = include_str!("../fixtures/connectors_query_params.supergraph.graphql")
            .replace("__BASE_URL__", &base_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(&supergraph_path, sdl).expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"query { searchPosts(q: "hello", tag: "rust") { id title } }"#,
                None,
                None,
            )
            .await;

        assert!(res.status().is_success());
        let body = res.json_body().await;
        assert!(body.get("errors").is_none(), "{body:?}");
        let post = body
            .get("data")
            .expect("data")
            .get("searchPosts")
            .expect("searchPosts");
        assert_eq!(json_scalar_as_string(post.get("id").expect("id")), "1");

        wait_until_mock_matched(&mock_upstream)
            .await
            .expect("upstream GET with merged query params");
    }

    #[ntex::test]
    async fn connector_is_success_maps_404_with_selection_literal() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let mock_upstream = server
            .mock("GET", "/probe-404")
            .expect_at_least(1)
            .with_status(404)
            .with_header("content-type", "application/json")
            .with_body("{}")
            .create();

        let sdl = include_str!("../fixtures/connectors_is_success_404.supergraph.graphql")
            .replace("__BASE_URL__", &base_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(&supergraph_path, sdl).expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(r#"query { probe404 }"#, None, None)
            .await;

        assert!(res.status().is_success());
        let body = res.json_body().await;
        assert!(body.get("errors").is_none(), "{body:?}");
        let ok = body
            .get("data")
            .expect("data")
            .get("probe404")
            .expect("probe404")
            .as_bool();
        assert_eq!(ok, Some(true));

        wait_until_mock_matched(&mock_upstream)
            .await
            .expect("upstream GET 404 treated as success");
    }

    #[ntex::test]
    async fn connector_http_path_segments_join_url() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let mock_upstream = server
            .mock("GET", "/v1/widgets/42")
            .expect_at_least(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":42,"title":"Widget"}"#)
            .create();

        let sdl = include_str!("../fixtures/connectors_http_path_segments.supergraph.graphql")
            .replace("__BASE_URL__", &base_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(&supergraph_path, sdl).expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(r#"query { widgetPost(id: "42") { id title } }"#, None, None)
            .await;

        assert!(res.status().is_success());
        let body = res.json_body().await;
        assert!(body.get("errors").is_none(), "{body:?}");
        let post = body
            .get("data")
            .expect("data")
            .get("widgetPost")
            .expect("widgetPost");
        assert_eq!(json_scalar_as_string(post.get("id").expect("id")), "42");

        wait_until_mock_matched(&mock_upstream)
            .await
            .expect("upstream GET with source + connect path segments");
    }

    #[ntex::test]
    async fn connector_upstream_failure_returns_graphql_error_with_template_message() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let mock_upstream = server
            .mock("GET", "/gated/99")
            .expect_at_least(1)
            .with_status(403)
            .with_header("content-type", "application/json")
            .with_body(r#"{"message":"forbidden"}"#)
            .create();

        let sdl = include_str!("../fixtures/connectors_upstream_error_message.supergraph.graphql")
            .replace("__BASE_URL__", &base_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(&supergraph_path, sdl).expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                error_masking:
                    subgraphs:
                        products:
                            enabled: false
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(r#"query { gated(id: "99") }"#, None, None)
            .await;

        assert!(res.status().is_success());
        let body = res.json_body().await;
        let errors = body.get("errors").expect("expected GraphQL errors");
        let first = errors
            .as_array()
            .and_then(|a| a.first())
            .expect("at least one error");
        let msg = first
            .get("message")
            .and_then(|m| m.as_str())
            .expect("error message");
        assert_eq!(msg, "Access denied 99");

        let extensions = first.get("extensions").expect("error.extensions");
        assert_eq!(
            extensions.get("code").and_then(|v| v.as_str()),
            Some("FORBIDDEN_ACCESS"),
            "errors.extensions.code should be overridden by the @connect mapping"
        );
        assert_eq!(
            extensions
                .get("http")
                .and_then(|h| h.get("status"))
                .and_then(|v| v.as_u64()),
            Some(403),
            "default extensions.http.status must remain"
        );
        let requested_id = extensions
            .get("requestedId")
            .expect("requestedId in extensions");
        let requested_id_str = json_scalar_as_string(requested_id);
        assert_eq!(
            requested_id_str, "99",
            "requestedId must come from the user-supplied extensions mapping"
        );

        wait_until_mock_matched(&mock_upstream)
            .await
            .expect("upstream GET 403");
    }

    /// Verifies the Apollo-style `isSuccess` mapping expression form (`$status->match([…])`)
    /// together with `errors.message`/`errors.extensions` selection mappings that read both the
    /// upstream response body (`$.error`) and `$response.headers.…->first` — including a
    /// quoted, dash-bearing header name. Mirrors the pattern documented at
    /// <https://www.apollographql.com/docs/graphos/connectors/responses/error-handling>.
    #[ntex::test]
    async fn connector_error_mapping_uses_response_headers_and_body() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let mock_upstream = server
            .mock("GET", "/ping")
            .expect_at_least(1)
            .with_status(503)
            .with_header("content-type", "application/json")
            .with_header("x-request-id", "req-987")
            .with_body(r#"{"error":"backend offline"}"#)
            .create();

        let sdl = include_str!(
            "../fixtures/connectors_response_headers_error_mapping.supergraph.graphql"
        )
        .replace("__BASE_URL__", &base_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(&supergraph_path, sdl).expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                error_masking:
                    subgraphs:
                        products:
                            enabled: false
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(r#"query { ping }"#, None, None)
            .await;

        assert!(res.status().is_success());
        let body = res.json_body().await;
        let errors = body.get("errors").expect("expected GraphQL errors");
        let first = errors
            .as_array()
            .and_then(|a| a.first())
            .expect("at least one error");
        assert_eq!(
            first.get("message").and_then(|m| m.as_str()),
            Some("backend offline"),
            "errors.message must come from `$.error` in the response body"
        );
        let extensions = first.get("extensions").expect("error.extensions");
        assert_eq!(
            extensions.get("code").and_then(|v| v.as_str()),
            Some("UPSTREAM_FAILURE"),
        );
        assert_eq!(
            extensions
                .get("http")
                .and_then(|h| h.get("status"))
                .and_then(|v| v.as_u64()),
            Some(503),
        );
        let request_id = extensions
            .get("requestId")
            .expect("requestId in extensions")
            .as_str()
            .expect("requestId is string");
        assert_eq!(
            request_id, "req-987",
            "requestId must read `x-request-id` via $response.headers.…->first"
        );

        wait_until_mock_matched(&mock_upstream)
            .await
            .expect("upstream GET 503");
    }

    #[ntex::test]
    async fn connector_returns_interface_type_with_typename_dispatch() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let m_article = server
            .mock("GET", "/nodes/a-1")
            .expect_at_least(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"id":"a-1","slug":"hello","__typename":"Article","title":"Hello World"}"#,
            )
            .create();
        let m_video = server
            .mock("GET", "/nodes/v-9")
            .expect_at_least(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":"v-9","slug":"intro","__typename":"Video","duration":120}"#)
            .create();

        let sdl = include_str!("../fixtures/connectors_interface_root.supergraph.graphql")
            .replace("__BASE_URL__", &base_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(&supergraph_path, sdl).expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"query { node(id: "a-1") { __typename id slug ... on Article { title } ... on Video { duration } } }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success());
        let body = res.json_body().await;
        assert!(body.get("errors").is_none(), "{body:?}");
        let node = body.get("data").and_then(|d| d.get("node")).expect("node");
        assert_eq!(
            node.get("__typename").and_then(|v| v.as_str()),
            Some("Article")
        );
        assert_eq!(node.get("id").and_then(|v| v.as_str()), Some("a-1"));
        assert_eq!(
            node.get("title").and_then(|v| v.as_str()),
            Some("Hello World")
        );
        wait_until_mock_matched(&m_article)
            .await
            .expect("upstream GET /nodes/a-1");

        let res = router
            .send_graphql_request(
                r#"query { node(id: "v-9") { __typename id ... on Video { duration } ... on Article { title } } }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success());
        let body = res.json_body().await;
        assert!(body.get("errors").is_none(), "{body:?}");
        let node = body.get("data").and_then(|d| d.get("node")).expect("node");
        assert_eq!(
            node.get("__typename").and_then(|v| v.as_str()),
            Some("Video")
        );
        assert_eq!(node.get("duration").and_then(|v| v.as_i64()), Some(120));
        wait_until_mock_matched(&m_video)
            .await
            .expect("upstream GET /nodes/v-9");
    }

    #[ntex::test]
    async fn connector_resolves_interface_list_with_match_and_spread() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let m = server
            .mock("GET", "/products")
            .expect_at_least(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"results":[
                    {"id":"b-1","title":"Hi","price":9.5,"type":"book","author":"Ada"},
                    {"id":"m-1","title":"Mov","price":12.0,"type":"movie","director":"Lin"}
                ]}"#,
            )
            .create();

        let sdl = include_str!("../fixtures/connectors_interface_match_spread.supergraph.graphql")
            .replace("__BASE_URL__", &base_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(&supergraph_path, sdl).expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"query {
                    products {
                        __typename id title price
                        ... on Book { author }
                        ... on Movie { director }
                    }
                }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success());
        let body = res.json_body().await;
        assert!(body.get("errors").is_none(), "{body:?}");
        let products = body
            .get("data")
            .and_then(|d| d.get("products"))
            .and_then(|p| p.as_array().cloned())
            .expect("products array");
        assert_eq!(products.len(), 2);
        let book = &products[0];
        assert_eq!(
            book.get("__typename").and_then(|v| v.as_str()),
            Some("Book")
        );
        assert_eq!(book.get("id").and_then(|v| v.as_str()), Some("b-1"));
        assert_eq!(book.get("author").and_then(|v| v.as_str()), Some("Ada"));
        let movie = &products[1];
        assert_eq!(
            movie.get("__typename").and_then(|v| v.as_str()),
            Some("Movie")
        );
        assert_eq!(movie.get("id").and_then(|v| v.as_str()), Some("m-1"));
        assert_eq!(movie.get("director").and_then(|v| v.as_str()), Some("Lin"));
        wait_until_mock_matched(&m)
            .await
            .expect("upstream products");
    }

    #[ntex::test]
    async fn connector_resolves_union_with_match_at_catchall_error() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let m = server
            .mock("GET", "/search")
            .match_query(mockito::Matcher::AnyOf(vec![mockito::Matcher::UrlEncoded(
                "q".into(),
                "stuff".into(),
            )]))
            .expect_at_least(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"results":[
                    {"resultType":"book","id":"b-1","title":"T"},
                    {"resultType":"author","id":"a-1","name":"Ada"},
                    {"resultType":"movie"}
                ]}"#,
            )
            .create();

        let sdl = include_str!("../fixtures/connectors_union_match_spread.supergraph.graphql")
            .replace("__BASE_URL__", &base_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(&supergraph_path, sdl).expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"query {
                    search(query: "stuff") {
                        __typename
                        ... on Book { id title }
                        ... on Author { id name }
                        ... on SearchError { message }
                    }
                }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success());
        let body = res.json_body().await;
        assert!(body.get("errors").is_none(), "{body:?}");
        let arr = body
            .get("data")
            .and_then(|d| d.get("search"))
            .and_then(|p| p.as_array().cloned())
            .expect("search array");
        assert_eq!(arr.len(), 3);
        assert_eq!(
            arr[0].get("__typename").and_then(|v| v.as_str()),
            Some("Book")
        );
        assert_eq!(arr[0].get("title").and_then(|v| v.as_str()), Some("T"));
        assert_eq!(
            arr[1].get("__typename").and_then(|v| v.as_str()),
            Some("Author")
        );
        assert_eq!(arr[1].get("name").and_then(|v| v.as_str()), Some("Ada"));
        assert_eq!(
            arr[2].get("__typename").and_then(|v| v.as_str()),
            Some("SearchError")
        );
        assert_eq!(
            arr[2].get("message").and_then(|v| v.as_str()),
            Some("bad search result type: movie")
        );
        wait_until_mock_matched(&m).await.expect("upstream search");
    }

    #[ntex::test]
    async fn connector_decodes_text_plain_response_via_selection_methods() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        let m_version = server
            .mock("GET", "/version")
            .expect_at_least(1)
            .with_status(200)
            .with_header("content-type", "text/plain; charset=utf-8")
            .with_body("  v1.2.3\n")
            .create();
        let m_count = server
            .mock("GET", "/count")
            .expect_at_least(1)
            .with_status(200)
            .with_header("content-type", "text/plain")
            .with_body("42")
            .create();

        let sdl = include_str!("../fixtures/connectors_text_plain.supergraph.graphql")
            .replace("__BASE_URL__", &base_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(&supergraph_path, sdl).expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(r#"query { serverVersion }"#, None, None)
            .await;
        assert!(res.status().is_success());
        let body = res.json_body().await;
        assert!(body.get("errors").is_none(), "{body:?}");
        assert_eq!(
            body.get("data")
                .and_then(|d| d.get("serverVersion"))
                .and_then(|v| v.as_str()),
            Some("v1.2.3")
        );
        wait_until_mock_matched(&m_version)
            .await
            .expect("upstream GET /version");

        let res = router
            .send_graphql_request(r#"query { visitorCount }"#, None, None)
            .await;
        assert!(res.status().is_success());
        let body = res.json_body().await;
        assert!(body.get("errors").is_none(), "{body:?}");
        assert_eq!(
            body.get("data")
                .and_then(|d| d.get("visitorCount"))
                .and_then(|v| v.as_i64()),
            Some(42)
        );
        wait_until_mock_matched(&m_count)
            .await
            .expect("upstream GET /count");
    }

    #[ntex::test]
    async fn connector_propagates_client_header_to_upstream() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let base_url = format!("http://{host}/");

        // The fixture forwards `X-User-Auth` (client) into upstream `Authorization`,
        // and `X-Tenant` (client) into upstream `X-Forwarded-Tenant` via @source.
        let mock_upstream = server
            .mock("GET", "/posts/7")
            .expect_at_least(1)
            .match_header("authorization", "Bearer client-token")
            .match_header("x-forwarded-tenant", "acme")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":7,"title":"Forwarded"}"#)
            .create();

        let sdl = include_str!("../fixtures/connectors_headers_propagate.supergraph.graphql")
            .replace("__BASE_URL__", &base_url);
        let file = NamedTempFile::with_suffix(".graphql").expect("temp supergraph");
        let supergraph_path = file.path().to_str().expect("utf8 path").to_string();
        fs::write(&supergraph_path, sdl).expect("write supergraph");

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                    source: file
                    path: {supergraph_path}
                "#,
            ))
            .build()
            .start()
            .await;

        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::HeaderName::from_static("x-user-auth"),
            http::HeaderValue::from_static("Bearer client-token"),
        );
        headers.insert(
            http::HeaderName::from_static("x-tenant"),
            http::HeaderValue::from_static("acme"),
        );
        let res = router
            .send_graphql_request(
                r#"query { forwardedPost(id: "7") { id title } }"#,
                None,
                Some(headers),
            )
            .await;

        let status = res.status();
        let body = res.json_body().await;
        assert!(
            status.is_success() && body.get("errors").is_none(),
            "expected propagation success, got status={status:?} body={body:?}",
        );
        let post = body
            .get("data")
            .expect("data")
            .get("forwardedPost")
            .expect("forwardedPost");
        assert_eq!(json_scalar_as_string(post.get("id").expect("id")), "7");

        wait_until_mock_matched(&mock_upstream)
            .await
            .expect("upstream GET /posts/7 with propagated headers");
    }
}
