//! Rejected fields reached through both a plain selection and an inline fragment, and
//! mutations that authorization nulls part way through. No token in any of these.
#[cfg(test)]
mod authorization_rejected_paths_e2e_tests {
    use bytes::Bytes;
    use serde_json::{json, Value};

    use crate::testkit::{ClientResponseExt, RequestLike, ResponseLike, TestRouter, TestSubgraphs};

    const JWT: &str = "jwt:\n  enabled: true\n  require_authentication: false\n  jwks_providers:\n    - source: file\n      path: ./jwks.rsa512.json\n";

    fn json_response(body: Value) -> Option<ResponseLike> {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        Some(ResponseLike {
            status: axum::http::StatusCode::OK,
            headers,
            body: Some(Bytes::from(body.to_string())),
        })
    }

    fn body_of(request: &RequestLike) -> String {
        String::from_utf8_lossy(request.body.as_deref().unwrap_or_default()).to_string()
    }

    // `a` has the profile (email included, it's what `badge` requires), `b` has `badge`
    fn profiles(request: RequestLike) -> Option<ResponseLike> {
        match request.path.as_str() {
            "/a" => json_response(json!({ "data": { "node": {
                "__typename": "User",
                "profile": {
                    "__typename": "Profile",
                    "id": "1",
                    "publicName": "Ann",
                    "email": "ann@example.com",
                    "ssn": "123-45-6789"
                }
            } } })),
            "/b" => json_response(json!({ "data": { "_entities": [
                { "__typename": "Profile", "badge": "gold" }
            ] } })),
            _ => None,
        }
    }

    async fn send(router: &crate::testkit::TestRouter<crate::testkit::Started>, q: &str) -> Value {
        let response = router.send_graphql_request(q, None, None).await;
        serde_json::from_str(&response.string_body().await).unwrap()
    }

    #[ntex::test]
    /// `email` needs a scope but gets fetched anyway as `badge`'s input. A typed `profile`
    /// next to the plain one must not drop the plain one's rejection of `email`.
    async fn plain_rejection_survives_a_typed_sibling() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(profiles)
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                "supergraph:\n  source: file\n  path: ../bin/router/fixture/tests/authz-typed-and-plain-paths.supergraph.graphql\n{JWT}"
            ))
            .build()
            .start()
            .await;

        for query in [
            "{ node { profile { publicName email badge } ... on User { profile { publicName ssn } } } }",
            "{ node { ... on User { profile { publicName ssn } } profile { publicName email badge } } }",
        ] {
            let response = send(&router, query).await;
            let profile = &response["data"]["node"]["profile"];
            assert_eq!(profile["email"], Value::Null, "{query}: {response}");
            assert_eq!(profile["ssn"], Value::Null, "{query}: {response}");
            assert_eq!(profile["publicName"], json!("Ann"), "{query}: {response}");
        }
    }

    async fn start_profiles(
        on_request: fn(RequestLike) -> Option<ResponseLike>,
    ) -> (
        TestSubgraphs<crate::testkit::Started>,
        TestRouter<crate::testkit::Started>,
    ) {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(on_request)
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                "supergraph:\n  source: file\n  path: ../bin/router/fixture/tests/authz-typed-and-plain-paths.supergraph.graphql\n{JWT}"
            ))
            .build()
            .start()
            .await;
        (subgraphs, router)
    }

    #[ntex::test]
    /// The typed `profile` has nothing left once `ssn` is out, but the plain one still has
    /// fields and hits the same object: `profile` stays, only `ssn` is null
    async fn emptied_typed_field_kept_by_plain_sibling() {
        let (_subgraphs, router) = start_profiles(profiles).await;
        for query in [
            "{ node { profile { publicName email badge } ... on User { profile { ssn } } } }",
            "{ node { ... on User { profile { ssn } } profile { publicName email badge } } }",
        ] {
            let response = send(&router, query).await;
            let profile = &response["data"]["node"]["profile"];
            assert_eq!(profile["publicName"], json!("Ann"), "{query}: {response}");
            assert_eq!(profile["badge"], json!("gold"), "{query}: {response}");
            assert_eq!(profile["email"], Value::Null, "{query}: {response}");
            assert_eq!(profile["ssn"], Value::Null, "{query}: {response}");
        }
    }

    #[ntex::test]
    /// `profile` with fields left under `... on Doc` says nothing about a User: its emptied
    /// `profile` still goes, `ssn` never shows
    async fn emptied_typed_field_not_kept_by_other_type() {
        let (_subgraphs, router) = start_profiles(profiles).await;
        let query =
            "{ node { ... on User { profile { ssn } } ... on Doc { profile { publicName } } } }";
        let response = send(&router, query).await;
        assert_eq!(
            response["data"]["node"]["profile"],
            Value::Null,
            "{query}: {response}"
        );
    }

    #[ntex::test]
    /// `item` is non-null and the `SecretItem` it returns is nulled for no token, so `data`
    /// is null and `charge` never runs, even with `extra` coming from the other subgraph.
    async fn rejected_root_field_stops_the_mutation() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|request| {
                let body = body_of(&request);
                match request.path.as_str() {
                    "/a" => json_response(json!({ "data": { "item": {
                        "__typename": "SecretItem", "id": "1", "title": "t"
                    } } })),
                    "/b" if body.contains("_entities") => json_response(json!({ "data": {
                        "_entities": [{ "__typename": "SecretItem", "extra": "x" }]
                    } })),
                    "/b" => json_response(json!({ "data": { "charge": true } })),
                    _ => None,
                }
            })
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                "supergraph:\n  source: file\n  path: ../bin/router/fixture/tests/authz-mutation-stop.supergraph.graphql\n{JWT}"
            ))
            .build()
            .start()
            .await;

        let response = send(
            &router,
            "mutation { item { title extra ... on SecretItem { id } } charge }",
        )
        .await;
        assert_eq!(response["data"], Value::Null, "{response}");
        let charged = subgraphs
            .get_requests_log("b")
            .unwrap_or_default()
            .iter()
            .filter(|request| body_of(request).contains("charge"))
            .count();
        assert_eq!(charged, 0, "{response}");
    }
}
