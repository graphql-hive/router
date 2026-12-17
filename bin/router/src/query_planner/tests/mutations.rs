use crate::query_planner::{
    tests::testkit::{build_query_plan_from_sdl, build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

#[test]
fn mutations() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation {
          addProduct(input: { name: "new", price: 599.99 }) {
            name
            price
            isExpensive
            isAvailable
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { addProduct(input: {name: "new", price: 599.99}) { name price __typename id } }
      mutation

    [1] b   after [0]
      merge
        addProduct
      in
        ... on Product { __typename id price }
      out
        ... on Product { isAvailable isExpensive }
    "#);

    Ok(())
}

#[test]
fn many_fields_two_same_graph() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation {
          five: add(num: 5)
          ten: multiply(by: 2)
          twelve: add(num: 2)
          final: delete
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] c               -
      [1] a               -
      [2] c               -
      [3] b               -

    [0] c
      out
        { five: add(num: 5) }
      mutation

    [1] a
      out
        { ten: multiply(by: 2) }
      mutation

    [2] c
      out
        { twelve: add(num: 2) }
      mutation

    [3] b
      out
        { final: delete }
      mutation
    ");

    let document = parse_operation(
        r#"
        mutation {
          five: add(num: 5)
          seven: add(num: 2)
          fourteen: multiply(by: 2)
          sixteen: add(num: 2)
          final: delete
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] c               -
      [1] a               -
      [2] c               -
      [3] b               -

    [0] c
      out
        { five: add(num: 5) seven: add(num: 2) }
      mutation

    [1] a
      out
        { fourteen: multiply(by: 2) }
      mutation

    [2] c
      out
        { sixteen: add(num: 2) }
      mutation

    [3] b
      out
        { final: delete }
      mutation
    ");

    Ok(())
}

/// Three mutations in a row on one subgraph go in one fetch. After the first two are merged,
/// the third one has to still count as next to them.
#[test]
fn three_fields_in_a_row_same_graph() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation {
          one: add(num: 1)
          two: add(num: 2)
          three: add(num: 3)
          final: delete
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] c               -
      [1] b               -

    [0] c
      out
        { one: add(num: 1) two: add(num: 2) three: add(num: 3) }
      mutation

    [1] b
      out
        { final: delete }
      mutation
    ");

    Ok(())
}

/// `count` starts only once `create` is done, and that includes `isExpensive` from `b`.
#[test]
fn next_field_waits_for_entity_fetch_of_previous_one() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation {
          create: addProduct(input: { name: "new", price: 599.99 }) {
            isExpensive
          }
          count: add(num: 1)
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               -

    [0] a
      out
        { create: addProduct(input: {name: "new", price: 599.99}) { __typename id price } }
      mutation

    [1] b   after [0]
      merge
        create
      in
        ... on Product { __typename id price }
      out
        ... on Product { isExpensive }

    [2] c
      out
        { count: add(num: 1) }
      mutation
    "#);

    Ok(())
}

/// Same as above, with the entity fetch behind `@include`.
#[test]
fn next_field_waits_for_conditional_entity_fetch_of_previous_one() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation ($includeRemote: Boolean!) {
          create: addProduct(input: { name: "new", price: 599.99 }) {
            ... on Product @include(if: $includeRemote) {
              isExpensive
            }
          }
          count: add(num: 1)
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    variables
      $includeRemote: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               -

    [0] a
      out
        {
          create: addProduct(input: {name: "new", price: 599.99}) {
            ... on Product @include(if: $includeRemote) { __typename id price }
          }
        }
      vars
        $includeRemote
      mutation

    [1] b   after [0]
      merge
        create
      in
        ... on Product { __typename id price }
      out
        ... on Product { ... on Product @include(if: $includeRemote) { isExpensive } }
      vars
        $includeRemote

    [2] c
      out
        { count: add(num: 1) }
      mutation
    "#);

    Ok(())
}

/// `create` and `multiply` are both in `a`, but `create` needs `b` for `isExpensive`.
/// A mutation field is done only when all of its data is, so `double` waits for `b`
/// in a request of its own, and can't change what `b` reads.
#[test]
fn neighbours_in_one_graph_wait_for_the_first_ones_entity_fetch() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation {
          create: addProduct(input: { name: "new", price: 599.99 }) {
            isExpensive
          }
          double: multiply(by: 2)
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               -

    [0] a
      out
        { create: addProduct(input: {name: "new", price: 599.99}) { __typename id price } }
      mutation

    [1] b   after [0]
      merge
        create
      in
        ... on Product { __typename id price }
      out
        ... on Product { isExpensive }

    [2] a
      out
        { double: multiply(by: 2) }
      mutation
    "#);

    Ok(())
}

/// `create` needs `b` for `isExpensive`, so `double` waits for it in a request of its own,
/// and `count` in `c` waits for `double`.
#[test]
fn next_graph_waits_for_entity_fetch_of_the_group() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation {
          create: addProduct(input: { name: "new", price: 599.99 }) {
            isExpensive
          }
          double: multiply(by: 2)
          count: add(num: 1)
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               -
      [3] c               -

    [0] a
      out
        { create: addProduct(input: {name: "new", price: 599.99}) { __typename id price } }
      mutation

    [1] b   after [0]
      merge
        create
      in
        ... on Product { __typename id price }
      out
        ... on Product { isExpensive }

    [2] a
      out
        { double: multiply(by: 2) }
      mutation

    [3] c
      out
        { count: add(num: 1) }
      mutation
    "#);

    Ok(())
}

/// Same as above, with the entity fetch on the second field of the group.
#[test]
fn next_graph_waits_for_entity_fetch_of_a_later_field_in_the_group() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation {
          double: multiply(by: 2)
          create: addProduct(input: { name: "new", price: 599.99 }) {
            isExpensive
          }
          count: add(num: 1)
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               -

    [0] a
      out
        {
          double: multiply(by: 2)
          create: addProduct(input: {name: "new", price: 599.99}) { __typename id price }
        }
      mutation

    [1] b   after [0]
      merge
        create
      in
        ... on Product { __typename id price }
      out
        ... on Product { isExpensive }

    [2] c
      out
        { count: add(num: 1) }
      mutation
    "#);

    Ok(())
}

/// `final` is in `b`, like the entity fetch for `isExpensive`. It's a mutation of its own, so it
/// still waits for that fetch, and the two stay apart.
#[test]
fn next_graph_waits_for_entity_fetch_to_the_same_graph() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation {
          create: addProduct(input: { name: "new", price: 599.99 }) {
            isExpensive
          }
          double: multiply(by: 2)
          final: delete
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               -
      [3] b               -

    [0] a
      out
        { create: addProduct(input: {name: "new", price: 599.99}) { __typename id price } }
      mutation

    [1] b   after [0]
      merge
        create
      in
        ... on Product { __typename id price }
      out
        ... on Product { isExpensive }

    [2] a
      out
        { double: multiply(by: 2) }
      mutation

    [3] b
      out
        { final: delete }
      mutation
    "#);

    Ok(())
}

/// `one` and `two` are both in `c`, but `create` is between them, so they aren't a group.
#[test]
fn fields_of_one_graph_with_another_graph_between_stay_apart() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation {
          one: add(num: 1)
          create: addProduct(input: { name: "new", price: 599.99 }) {
            isExpensive
          }
          two: add(num: 2)
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    fetches
      fetch               after
      [0] c               -
      [1] a               -
      [2] b               [1]
      [3] c               -

    [0] c
      out
        { one: add(num: 1) }
      mutation

    [1] a
      out
        { create: addProduct(input: {name: "new", price: 599.99}) { __typename id price } }
      mutation

    [2] b   after [1]
      merge
        create
      in
        ... on Product { __typename id price }
      out
        ... on Product { isExpensive }

    [3] c
      out
        { two: add(num: 2) }
      mutation
    "#);

    Ok(())
}

/// A field under `@include` still goes in the request of its group.
#[test]
fn conditional_field_stays_in_its_group() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation ($x: Boolean!) {
          one: add(num: 1) @include(if: $x)
          two: add(num: 2)
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $x: Boolean!

    fetches
      fetch               after
      [0] c               -

    [0] c
      out
        { one: add(num: 1) @include(if: $x) two: add(num: 2) }
      vars
        $x
      mutation
    ");

    Ok(())
}

#[test]
fn shareable_mutation_field_runs_once() -> Result<(), Box<dyn Error>> {
    init_logger();
    // `createOrder` lives in both subgraphs, but `total` only in a and `eta` only in b.
    // The mutation must hit one subgraph, the rest comes through an entity call.
    let supergraph = r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "")
            B @join__graph(name: "b", url: "")
        }
        type Query @join__type(graph: A) @join__type(graph: B) {
            ping: Boolean @join__field(graph: A)
        }
        type Mutation @join__type(graph: A) @join__type(graph: B) {
            createOrder: Order
        }
        type Order @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            total: Int @join__field(graph: A)
            eta: String @join__field(graph: B)
        }
    "#;
    let query_plan = build_query_plan_from_sdl(
        supergraph,
        parse_operation("mutation { createOrder { total eta } }"),
        Default::default(),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { createOrder { total __typename id } }
      mutation

    [1] b   after [0]
      merge
        createOrder
      in
        ... on Order { __typename id }
      out
        ... on Order { eta }
    ");

    // everything is in b, so no reason to start in a
    let query_plan = build_query_plan_from_sdl(
        supergraph,
        parse_operation("mutation { createOrder { id eta } }"),
        Default::default(),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { createOrder { id eta } }
      mutation
    ");

    Ok(())
}

#[test]
fn mutation_key_does_not_jump_between_subgraphs() -> Result<(), Box<dyn Error>> {
    init_logger();
    // `Mutation` has a key in both subgraphs. Jumping from one `Mutation` to the other
    // through `_entities` would run `createOrder` twice.
    // b can't be jumped to for `Order`, so the mutation has to start in b.
    let supergraph = r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "")
            B @join__graph(name: "b", url: "")
        }
        type Query @join__type(graph: A) @join__type(graph: B) {
            ping: Boolean @join__field(graph: A)
        }
        type Mutation @join__type(graph: A, key: "__typename") @join__type(graph: B, key: "__typename") {
            createOrder: Order
        }
        type Order @join__type(graph: A, key: "id") @join__type(graph: B, key: "id", resolvable: false) {
            id: ID!
            total: Int @join__field(graph: A)
            eta: String @join__field(graph: B)
        }
    "#;
    let query_plan = build_query_plan_from_sdl(
        supergraph,
        parse_operation("mutation { createOrder { total eta } }"),
        Default::default(),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]

    [0] b
      out
        { createOrder { eta __typename id } }
      mutation

    [1] a   after [0]
      merge
        createOrder
      in
        ... on Order { __typename id }
      out
        ... on Order { total }
    ");

    Ok(())
}

#[test]
fn shareable_mutation_field_in_conditional_fragment_runs_once() -> Result<(), Box<dyn Error>> {
    init_logger();
    // The fragment keeps its @include, so it reaches the planner as one root selection.
    // No subgraph has all of it (`cancelOrder` is only in c), but each mutation field
    // inside it still has to run once, and in order.
    let supergraph = r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "")
            B @join__graph(name: "b", url: "")
            C @join__graph(name: "c", url: "")
        }
        type Query @join__type(graph: A) @join__type(graph: B) @join__type(graph: C) {
            ping: Boolean @join__field(graph: A)
        }
        type Mutation @join__type(graph: A) @join__type(graph: B) @join__type(graph: C) {
            createOrder: Order @join__field(graph: A) @join__field(graph: B)
            cancelOrder: Boolean @join__field(graph: C)
        }
        type Order @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            total: Int @join__field(graph: A)
            eta: String @join__field(graph: B)
        }
    "#;
    let query_plan = build_query_plan_from_sdl(
        supergraph,
        parse_operation(
            r#"
            mutation ($run: Boolean!) {
              ... on Mutation @include(if: $run) {
                createOrder { total eta }
                cancelOrder
              }
            }
            "#,
        ),
        Default::default(),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $run: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               -

    [0] a
      out
        { ... on Mutation @include(if: $run) { createOrder { total __typename id } } }
      vars
        $run
      mutation

    [1] b   after [0]
      merge
        createOrder
      in
        ... on Order { __typename id }
      out
        ... on Order { ... on Order @include(if: $run) { eta } }
      vars
        $run

    [2] c
      out
        { ... on Mutation @include(if: $run) { cancelOrder } }
      vars
        $run
      mutation
    ");

    Ok(())
}

#[test]
fn shareable_mutation_field_picks_subgraph_by_whole_plan() -> Result<(), Box<dyn Error>> {
    init_logger();
    // From a, `l1`, `l2` and `l3` come in one entity call to c.
    // From b, they're local, but `x` takes two calls in a row (b -> e -> d).
    // Counted per leaf, a looks more expensive (three trips vs one longer one),
    // but its plan has fewer fetches, so a it is.
    let supergraph = r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "")
            B @join__graph(name: "b", url: "")
            C @join__graph(name: "c", url: "")
            D @join__graph(name: "d", url: "")
            E @join__graph(name: "e", url: "")
        }
        type Query @join__type(graph: A) @join__type(graph: B) @join__type(graph: C) @join__type(graph: D) @join__type(graph: E) {
            ping: Boolean @join__field(graph: A)
        }
        type Mutation @join__type(graph: A) @join__type(graph: B) {
            createOrder: Order
        }
        type Order
            @join__type(graph: A, key: "id", resolvable: false)
            @join__type(graph: B, key: "id", resolvable: false)
            @join__type(graph: C, key: "id")
            @join__type(graph: D, key: "code")
            @join__type(graph: E, key: "id")
            @join__type(graph: E, key: "code")
        {
            id: ID! @join__field(graph: A) @join__field(graph: B) @join__field(graph: C) @join__field(graph: E)
            code: ID! @join__field(graph: D) @join__field(graph: E)
            x: Int @join__field(graph: A) @join__field(graph: D)
            l1: Int @join__field(graph: B) @join__field(graph: C)
            l2: Int @join__field(graph: B) @join__field(graph: C)
            l3: Int @join__field(graph: B) @join__field(graph: C)
        }
    "#;
    let query_plan = build_query_plan_from_sdl(
        supergraph,
        parse_operation("mutation { createOrder { x l1 l2 l3 } }"),
        Default::default(),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] c               [0]

    [0] a
      out
        { createOrder { x __typename id } }
      mutation

    [1] c   after [0]
      merge
        createOrder
      in
        ... on Order { __typename id }
      out
        ... on Order { l1 l2 l3 }
    ");

    Ok(())
}

#[test]
fn shareable_mutation_fields_stay_in_one_fetch() -> Result<(), Box<dyn Error>> {
    init_logger();
    // Both subgraphs can run both fields, but only b has `customer`.
    // Back to back mutation fields in the same subgraph go in one fetch,
    // so `cancelOrder` goes to b too, even though a could run it just as well on its own.
    let supergraph = r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "")
            B @join__graph(name: "b", url: "")
        }
        type Query @join__type(graph: A) @join__type(graph: B) {
            ping: Boolean @join__field(graph: A)
        }
        type Mutation @join__type(graph: A) @join__type(graph: B) {
            createOrder: Order
            cancelOrder(id: ID): Boolean
        }
        type Order @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            total: Int
            customer: Customer @join__field(graph: B)
        }
        type Customer @join__type(graph: B) {
            name: String
        }
    "#;
    let query_plan = build_query_plan_from_sdl(
        supergraph,
        parse_operation(
            "mutation { createOrder { id total customer { name } } cancelOrder(id: 1) }",
        ),
        Default::default(),
        Default::default(),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { createOrder { id total customer { name } } cancelOrder(id: 1) }
      mutation
    ");

    // same the other way around: `cancelOrder` goes where the field after it has to
    let query_plan = build_query_plan_from_sdl(
        supergraph,
        parse_operation(
            "mutation { cancelOrder(id: 1) createOrder { id total customer { name } } }",
        ),
        Default::default(),
        Default::default(),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { cancelOrder(id: 1) createOrder { id total customer { name } } }
      mutation
    ");

    Ok(())
}

#[test]
fn shareable_mutation_field_between_fields_of_one_subgraph() -> Result<(), Box<dyn Error>> {
    init_logger();
    // `first` and `third` only run in b. `second` reads `total` right in a.
    // In b it'd need an entity call to a, and `third` has to wait for that,
    // as `second` is done only when `total` is. So b can't run all three in one request,
    // and `second` goes to a.
    let supergraph = r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "")
            B @join__graph(name: "b", url: "")
        }
        type Query @join__type(graph: A) @join__type(graph: B) {
            ping: Boolean @join__field(graph: A)
        }
        type Mutation @join__type(graph: A) @join__type(graph: B) {
            first: Boolean @join__field(graph: B)
            second: Order
            third: Boolean @join__field(graph: B)
        }
        type Order @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            total: Int @join__field(graph: A)
        }
    "#;
    let query_plan = build_query_plan_from_sdl(
        supergraph,
        parse_operation("mutation { first second { total } third }"),
        Default::default(),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               -
      [2] b               -

    [0] b
      out
        { first }
      mutation

    [1] a
      out
        { second { total } }
      mutation

    [2] b
      out
        { third }
      mutation
    ");

    Ok(())
}

#[test]
fn mutation_field_waits_for_entity_fetch_of_the_field_before() -> Result<(), Box<dyn Error>> {
    init_logger();
    // All three run in b, but `second` needs a for `total`. `second` is done only when `total`
    // is, so `third` waits for that call, and can't change what a reads.
    let supergraph = r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "")
            B @join__graph(name: "b", url: "")
        }
        type Query @join__type(graph: A) @join__type(graph: B) {
            ping: Boolean @join__field(graph: A)
        }
        type Mutation @join__type(graph: B) {
            first: Boolean
            second: Order
            third: Boolean
        }
        type Order @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            total: Int @join__field(graph: A)
        }
    "#;
    let query_plan = build_query_plan_from_sdl(
        supergraph,
        parse_operation("mutation { first second { total } third }"),
        Default::default(),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]
      [2] b               -

    [0] b
      out
        { first second { __typename id } }
      mutation

    [1] a   after [0]
      merge
        second
      in
        ... on Order { __typename id }
      out
        ... on Order { total }

    [2] b
      out
        { third }
      mutation
    ");

    Ok(())
}

/// `create` is selected twice under one response key, so GraphQL runs it once, with both
/// selections. With both conditions on, `a` gets one request that has both.
#[test]
fn field_selected_twice_in_a_conditional_fragment_runs_once() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation ($a: Boolean!, $b: Boolean!) {
          ... on Mutation @include(if: $a) {
            create: addProduct(input: { name: "new", price: 1 }) @include(if: $b) { isExpensive }
            create: addProduct(input: { name: "new", price: 1 }) { id }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    variables
      $a: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               -

    [0] a
      out
        {
          ... on Mutation @include(if: $a) {
            create: addProduct(input: {name: "new", price: 1}) @include(if: $b) { __typename id price }
            ... on Mutation @include(if: $b) {
              ... on Mutation @include(if: $a) {
                create: addProduct(input: {name: "new", price: 1}) { id }
              }
            }
          }
        }
      vars
        $a, $b
      mutation

    [1] b   after [0]
      merge
        create
      in
        ... on Product { __typename id price }
      out
        ... on Product {
          ... on Product @include(if: $a) { ... on Product @include(if: $b) { isExpensive } }
        }
      vars
        $a, $b

    [2] a
      out
        {
          ... on Mutation @include(if: $a) {
            ... on Mutation @include(if: $__none_0) {
              create: addProduct(input: {name: "new", price: 1}) { id }
            }
          }
        }
      vars
        $a
      mutation
    "#);

    Ok(())
}

/// Same, with each selection in a root fragment of its own condition.
#[test]
fn field_selected_in_two_conditional_fragments_runs_once() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation ($a: Boolean!, $b: Boolean!) {
          ... on Mutation @include(if: $a) {
            create: addProduct(input: { name: "new", price: 1 }) { isExpensive }
          }
          ... on Mutation @include(if: $b) {
            create: addProduct(input: { name: "new", price: 1 }) { id }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    variables
      $a: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               -

    [0] a
      out
        {
          ... on Mutation @include(if: $a) {
            create: addProduct(input: {name: "new", price: 1}) { __typename id price }
            ... on Mutation @include(if: $b) {
              create: addProduct(input: {name: "new", price: 1}) { id }
            }
          }
        }
      vars
        $a, $b
      mutation

    [1] b   after [0]
      merge
        create
      in
        ... on Product { __typename id price }
      out
        ... on Product { ... on Product @include(if: $a) { isExpensive } }
      vars
        $a

    [2] a
      out
        {
          ... on Mutation @include(if: $b) {
            ... on Mutation @skip(if: $a) { create: addProduct(input: {name: "new", price: 1}) { id } }
          }
        }
      vars
        $a, $b
      mutation
    "#);

    Ok(())
}

/// The field runs at its first selection that's on, with what every selection that's on asks
/// for. With `$b` that's before `count`, without it after: two calls to `a` that never both run.
#[test]
fn field_selected_twice_with_another_between_runs_at_its_first_selection_that_is_on(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation ($b: Boolean!) {
          create: addProduct(input: { name: "new", price: 1 }) @include(if: $b) { isExpensive }
          count: add(num: 1)
          create: addProduct(input: { name: "new", price: 1 }) { id }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    variables
      $b: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               -
      [3] a               -

    [0] a
      out
        {
          create: addProduct(input: {name: "new", price: 1}) @include(if: $b) { __typename id price }
          ... on Mutation @include(if: $b) { create: addProduct(input: {name: "new", price: 1}) { id } }
        }
      vars
        $b
      mutation

    [1] b   after [0]
      merge
        create
      in
        ... on Product { __typename id price }
      out
        ... on Product { ... on Product @include(if: $b) { isExpensive } }
      vars
        $b

    [2] c
      out
        { count: add(num: 1) }
      mutation

    [3] a
      out
        { ... on Mutation @skip(if: $b) { create: addProduct(input: {name: "new", price: 1}) { id } } }
      vars
        $b
      mutation
    "#);

    Ok(())
}

/// `create` written `n` times with two conditions each and another field after it, then once
/// more with none
fn repeated_create(n: usize) -> String {
    let mut variables = Vec::new();
    let mut selections = String::new();
    for index in 0..n {
        variables.push(format!("$a{index}: Boolean!, $b{index}: Boolean!"));
        selections.push_str(&format!(
            r#"create: addProduct(input: {{ name: "new", price: 1 }}) @include(if: $a{index}) @skip(if: $b{index}) {{ id }}
            count{index}: add(num: {index})
            "#
        ));
    }
    selections.push_str(r#"create: addProduct(input: { name: "new", price: 1 }) { id }"#);
    format!("mutation ({}) {{ {selections} }}", variables.join(", "))
}

/// The last `create` runs on its own only when every one before is off: one condition per
/// earlier selection that the router works out (`$__none_k`), not a copy of the field per
/// combination
#[test]
fn field_selected_under_two_conditions_twice() -> Result<(), Box<dyn Error>> {
    init_logger();
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/mutations.supergraph.graphql",
        parse_operation(&repeated_create(2)),
    )?;
    insta::assert_snapshot!(format!("{query_plan}"), @r#"
    variables
      $a0: Boolean!, $b0: Boolean!, $a1: Boolean!, $b1: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] c               -
      [2] a               -
      [3] c               -
      [4] a               -

    [0] a
      out
        {
          create: addProduct(input: {name: "new", price: 1}) @include(if: $a0) @skip(if: $b0) { ..._s2 }
          ... on Mutation @include(if: $a0) {
            ... on Mutation @skip(if: $b0) {
              create: addProduct(input: {name: "new", price: 1}) @include(if: $a1) @skip(if: $b1) {
                ..._s2
              }
              create: addProduct(input: {name: "new", price: 1}) { ..._s2 }
            }
          }
        }
        fragment _s2 on Product { id }
      vars
        $a0, $b0, $a1, $b1
      mutation

    [1] c
      out
        { count0: add(num: 0) }
      mutation

    [2] a
      out
        {
          ... on Mutation @include(if: $__none_0) {
            create: addProduct(input: {name: "new", price: 1}) @include(if: $a1) @skip(if: $b1) {
              ..._s2
            }
            ... on Mutation @include(if: $a1) {
              ... on Mutation @skip(if: $b1) {
                create: addProduct(input: {name: "new", price: 1}) { ..._s2 }
              }
            }
          }
        }
        fragment _s2 on Product { id }
      vars
        $a1, $b1
      mutation

    [3] c
      out
        { count1: add(num: 1) }
      mutation

    [4] a
      out
        {
          ... on Mutation @include(if: $__none_0) {
            ... on Mutation @include(if: $__none_1) {
              create: addProduct(input: {name: "new", price: 1}) { id }
            }
          }
        }
      mutation
    "#);
    Ok(())
}

/// The same with 20 earlier selections: 2^20 copies before, linear now
#[test]
fn field_selected_under_many_conditions() -> Result<(), Box<dyn Error>> {
    init_logger();
    let started = std::time::Instant::now();
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/mutations.supergraph.graphql",
        parse_operation(&repeated_create(20)),
    )?;
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    let text = format!("{query_plan}");
    assert!(text.contains("@include(if: $__none_19)"), "{text}");
    Ok(())
}

fn adjacent_creates(n: usize) -> String {
    let variables: Vec<String> = (0..n)
        .map(|i| format!("$a{i}: Boolean!, $b{i}: Boolean!"))
        .collect();
    let selections: String = (0..n)
        .map(|i| {
            format!(
                r#"create: addProduct(input: {{ name: "new", price: 1 }}) @include(if: $a{i}) @skip(if: $b{i}) {{ id }} "#
            )
        })
        .collect();
    format!("mutation ({}) {{ {selections} }}", variables.join(", "))
}

/// Copies written one after another, nothing between: they run at the same position, so
/// they go out side by side and the subgraph merges them
#[test]
fn adjacent_copies_of_a_field_go_out_side_by_side() -> Result<(), Box<dyn Error>> {
    init_logger();
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/mutations.supergraph.graphql",
        parse_operation(&adjacent_creates(3)),
    )?;
    insta::assert_snapshot!(format!("{query_plan}"), @r#"
    variables
      $a0: Boolean!, $b0: Boolean!, $a1: Boolean!, $b1: Boolean!, $a2: Boolean!, $b2: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          create: addProduct(input: {name: "new", price: 1}) @include(if: $a0) @skip(if: $b0) { ..._s2 }
          create: addProduct(input: {name: "new", price: 1}) @include(if: $a1) @skip(if: $b1) { ..._s2 }
          create: addProduct(input: {name: "new", price: 1}) @include(if: $a2) @skip(if: $b2) { ..._s2 }
        }
        fragment _s2 on Product { id }
      vars
        $a0, $b0, $a1, $b1, $a2, $b2
      mutation
    "#);
    Ok(())
}

/// The request stays linear in the number of copies (each place used to repeat every later
/// copy, nested one level deeper)
#[test]
fn many_adjacent_copies_stay_linear() -> Result<(), Box<dyn Error>> {
    init_logger();
    let small = format!(
        "{}",
        build_query_plan_with_defaults(
            "fixture/tests/mutations.supergraph.graphql",
            parse_operation(&adjacent_creates(10)),
        )?
    );
    let big = format!(
        "{}",
        build_query_plan_with_defaults(
            "fixture/tests/mutations.supergraph.graphql",
            parse_operation(&adjacent_creates(30)),
        )?
    );
    assert!(!big.contains("__none"), "{big}");
    assert!(
        big.len() < small.len() * 4,
        "{} vs {}",
        big.len(),
        small.len()
    );
    Ok(())
}

/// The two `create`s sit in root fragments with the same condition, `count` between them.
/// Merging the fragments into the first would run the second `create` before `count`, so they
/// stay apart, and `create` runs before `count` only when its first selection is on.
#[test]
fn equal_root_fragments_around_another_field_keep_their_order() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation ($outer: Boolean!, $b: Boolean!) {
          ... on Mutation @include(if: $outer) {
            create: addProduct(input: { name: "new", price: 1 }) @include(if: $b) { isExpensive }
          }
          count: add(num: 1)
          ... on Mutation @include(if: $outer) {
            create: addProduct(input: { name: "new", price: 1 }) { id }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    variables
      $outer: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               -
      [3] a               -

    [0] a
      out
        {
          ... on Mutation @include(if: $outer) {
            create: addProduct(input: {name: "new", price: 1}) @include(if: $b) { __typename id price }
            ... on Mutation @include(if: $b) {
              ... on Mutation @include(if: $outer) {
                create: addProduct(input: {name: "new", price: 1}) { id }
              }
            }
          }
        }
      vars
        $outer, $b
      mutation

    [1] b   after [0]
      merge
        create
      in
        ... on Product { __typename id price }
      out
        ... on Product {
          ... on Product @include(if: $outer) { ... on Product @include(if: $b) { isExpensive } }
        }
      vars
        $outer, $b

    [2] c
      out
        { count: add(num: 1) }
      mutation

    [3] a
      out
        {
          ... on Mutation @include(if: $outer) {
            ... on Mutation @include(if: $__none_0) {
              create: addProduct(input: {name: "new", price: 1}) { id }
            }
          }
        }
      vars
        $outer
      mutation
    "#);

    Ok(())
}

/// The same, with both fragments inside another conditional one: a fragment is still the
/// root, so they don't merge across `count` either.
#[test]
fn equal_nested_root_fragments_around_another_field_keep_their_order() -> Result<(), Box<dyn Error>>
{
    init_logger();
    let document = parse_operation(
        r#"
        mutation ($wrap: Boolean!, $outer: Boolean!, $b: Boolean!) {
          ... on Mutation @include(if: $wrap) {
            ... on Mutation @include(if: $outer) {
              create: addProduct(input: { name: "new", price: 1 }) @include(if: $b) { isExpensive }
            }
            count: add(num: 1)
            ... on Mutation @include(if: $outer) {
              create: addProduct(input: { name: "new", price: 1 }) { id }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    variables
      $wrap: Boolean!, $outer: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               -
      [3] a               -

    [0] a
      out
        {
          ... on Mutation @include(if: $wrap) {
            ... on Mutation @include(if: $outer) {
              create: addProduct(input: {name: "new", price: 1}) @include(if: $b) {
                __typename
                id
                price
              }
              ... on Mutation @include(if: $b) {
                ... on Mutation @include(if: $wrap) {
                  ... on Mutation @include(if: $outer) {
                    create: addProduct(input: {name: "new", price: 1}) { id }
                  }
                }
              }
            }
          }
        }
      vars
        $wrap, $outer, $b
      mutation

    [1] b   after [0]
      merge
        create
      in
        ... on Product { __typename id price }
      out
        ... on Product {
          ... on Product @include(if: $wrap) {
            ... on Product @include(if: $outer) { ... on Product @include(if: $b) { isExpensive } }
          }
        }
      vars
        $wrap, $outer, $b

    [2] c
      out
        { ... on Mutation @include(if: $wrap) { count: add(num: 1) } }
      vars
        $wrap
      mutation

    [3] a
      out
        {
          ... on Mutation @include(if: $wrap) {
            ... on Mutation @include(if: $outer) {
              ... on Mutation @include(if: $__none_0) {
                create: addProduct(input: {name: "new", price: 1}) { id }
              }
            }
          }
        }
      vars
        $wrap, $outer
      mutation
    "#);

    Ok(())
}

/// A selection that `@include(if: $b) @skip(if: $b)` never lets run has no spot to take, and
/// the rest of the mutation plans as without it.
#[test]
fn selection_that_never_runs_is_left_out() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation ($a: Boolean!, $b: Boolean!) {
          create: addProduct(input: { name: "new", price: 1 }) @include(if: $a) { id }
          count: add(num: 1)
          create: addProduct(input: { name: "new", price: 1 }) @include(if: $b) @skip(if: $b) { id }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    variables
      $a: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] c               -

    [0] a
      out
        { create: addProduct(input: {name: "new", price: 1}) @include(if: $a) { id } }
      vars
        $a
      mutation

    [1] c
      out
        { count: add(num: 1) }
      mutation
    "#);

    Ok(())
}

/// `a` and `c` each run under `$on` at their first selection, with `b` and `d` always on. The
/// fetch for them all has two equal `@include(if: $on)` fragments, for `a` and for `c`, and
/// merging the second into the first would run `c` before `b`.
#[test]
fn equal_root_fragments_of_one_fetch_keep_their_order() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation ($on: Boolean!) {
          a: multiply(by: 1) @include(if: $on)
          b: multiply(by: 2)
          a: multiply(by: 1)
          c: multiply(by: 3) @include(if: $on)
          d: multiply(by: 4)
          c: multiply(by: 3)
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $on: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          a: multiply(by: 1) @include(if: $on)
          ... on Mutation @include(if: $on) { a: multiply(by: 1) }
          b: multiply(by: 2)
          ... on Mutation @skip(if: $on) { a: multiply(by: 1) }
          c: multiply(by: 3) @include(if: $on)
          ... on Mutation @include(if: $on) { c: multiply(by: 3) }
          d: multiply(by: 4)
          ... on Mutation @skip(if: $on) { c: multiply(by: 3) }
        }
      vars
        $on
      mutation
    ");

    Ok(())
}

/// The same, with a field under the second fragment that needs another fetch: `isExpensive`
/// is in b and requires `price` from a. The path to `create` goes into the second of the two
/// equal fragments, not the first one.
#[test]
fn equal_root_fragments_of_one_fetch_path_into_the_second() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation ($on: Boolean!) {
          ... on Mutation @include(if: $on) { a: multiply(by: 1) }
          b: multiply(by: 2)
          ... on Mutation @include(if: $on) {
            create: addProduct(input: { name: "new", price: 1 }) { isExpensive }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    variables
      $on: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        {
          ... on Mutation @include(if: $on) { a: multiply(by: 1) }
          b: multiply(by: 2)
          ... on Mutation @include(if: $on) {
            create: addProduct(input: {name: "new", price: 1}) { __typename id price }
          }
        }
      vars
        $on
      mutation

    [1] b   after [0]
      merge
        create
      in
        ... on Product { __typename id price }
      out
        ... on Product { ... on Product @include(if: $on) { isExpensive } }
      vars
        $on
    "#);

    Ok(())
}

/// A field under `@include(if: $b) @skip(if: $b)` never runs. With nothing else, the planner
/// has nothing to fetch, and that's a plan, not an error: callers of the planner, like the Node
/// addon, don't check for an empty operation first.
#[test]
fn mutation_with_every_field_skipped_has_an_empty_plan() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation ($b: Boolean!) {
          add(num: 1) @include(if: $b) @skip(if: $b)
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/mutations.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      none
    ");

    Ok(())
}

fn plan_mutation(query: &str) -> Result<String, Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/mutations.supergraph.graphql",
        parse_operation(query),
    )?;
    Ok(format!("{plan}"))
}

/// The second copy sits right after a first one that always runs: it goes next to it, its
/// fields too (here and in another subgraph)
#[test]
fn copy_right_after_an_unconditional_one_keeps_its_fields() -> Result<(), Box<dyn Error>> {
    init_logger();
    insta::assert_snapshot!(plan_mutation(
        r#"mutation { create: addProduct(input: { name: "new", price: 1 }) { id } create: addProduct(input: { name: "new", price: 1 }) { name } }"#
    )?, @r#"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { create: addProduct(input: {name: "new", price: 1}) { id name } }
      mutation
    "#);
    insta::assert_snapshot!(plan_mutation(
        r#"mutation { create: addProduct(input: { name: "new", price: 1 }) { id } create: addProduct(input: { name: "new", price: 1 }) { isAvailable } }"#
    )?, @r#"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { create: addProduct(input: {name: "new", price: 1}) { id __typename } }
      mutation

    [1] b   after [0]
      merge
        create
      in
        ... on Product { __typename id }
      out
        ... on Product { isAvailable }
    "#);
    insta::assert_snapshot!(plan_mutation(
        r#"mutation { create: addProduct(input: { name: "new", price: 1 }) @include(if: true) { id } create: addProduct(input: { name: "new", price: 1 }) { name } }"#
    )?, @r#"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { create: addProduct(input: {name: "new", price: 1}) { id name } }
      mutation
    "#);
    insta::assert_snapshot!(plan_mutation(
        r#"mutation ($t: Boolean!) { create: addProduct(input: { name: "new", price: 1 }) { id } create: addProduct(input: { name: "new", price: 1 }) @include(if: $t) { name } }"#
    )?, @r#"
    variables
      $t: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          create: addProduct(input: {name: "new", price: 1}) { id }
          create: addProduct(input: {name: "new", price: 1}) @include(if: $t) { name }
        }
      vars
        $t
      mutation
    "#);
    Ok(())
}

/// A fragment with a directive that isn't a condition doesn't change when its copy runs:
/// `isAvailable` is read right after the first `create`, before `double`
#[test]
fn copy_in_a_fragment_with_other_directives_runs_with_the_first() -> Result<(), Box<dyn Error>> {
    init_logger();
    insta::assert_snapshot!(plan_mutation(
        r#"mutation { create: addProduct(input: { name: "new", price: 1 }) { id } double: multiply(by: 2) ... on Mutation @audit { create: addProduct(input: { name: "new", price: 1 }) { isAvailable } } }"#
    )?, @r#"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               -

    [0] a
      out
        {
          create: addProduct(input: {name: "new", price: 1}) { id }
          ... on Mutation @audit {
            create: addProduct(input: {name: "new", price: 1}) { __typename id }
          }
        }
      mutation

    [1] b   after [0]
      merge
        create
      in
        ... on Product { __typename id }
      out
        ... on Product { ... on Product @audit { isAvailable } }

    [2] a
      out
        { double: multiply(by: 2) }
      mutation
    "#);
    Ok(())
}
