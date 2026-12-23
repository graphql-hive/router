import fs from "node:fs/promises";
import path from "node:path";
import { describe, it } from "node:test";
import { QueryPlanner } from "../dist/index.js";

const PLAN_METHODS = ['plan', 'planAsync'] as const;

describe("fixtures", async () => {
  for (const fixtureName of await fs.readdir("fixture")) {
    const fixtureDir = path.join("fixture", fixtureName);
    const supergraph = await fs.readFile(
      path.join(fixtureDir, "supergraph.graphql"),
      "utf-8",
    );
    for (const queryFile of await fs.readdir(fixtureDir)) {
      if (queryFile === "supergraph.graphql") continue;
      if (!queryFile.endsWith(".graphql")) continue;
      const query = await fs.readFile(
        path.join(fixtureDir, queryFile),
        "utf-8",
      );
      for (const planMethod of PLAN_METHODS) {
        it(`should ${planMethod} ${fixtureName}/${queryFile}`, async (t) => {
          const planner = new QueryPlanner(supergraph);
          const plan = await planner[planMethod](query, undefined, new Set(), 0);
          t.assert.snapshot(plan);
        });
      }
    }
  }
});

it("should expose consumer schema without federation internals", async (t) => {
  const supergraph = await fs.readFile(
    path.join("fixture", "simple-inaccessible", "supergraph.graphql"),
    "utf-8",
  );
  const planner = new QueryPlanner(supergraph);
  t.assert.snapshot(planner.consumerSchema);
});

function collectFetches(node: any, fetches: any[] = []): any[] {
  if (!node || typeof node !== "object") return fetches;
  if (node.kind === "Fetch" || node.kind === "BatchFetch") fetches.push(node);
  for (const value of Object.values(node)) collectFetches(value, fetches);
  return fetches;
}

it("should expose fetch ids and dependencies", async (t) => {
  const supergraph = await fs.readFile(
    path.join("fixture", "federation-example", "supergraph.graphql"),
    "utf-8",
  );
  const planner = new QueryPlanner(supergraph);

  const plan = planner.plan(
    "{ topProducts { upc inStock reviews { author { name } } } }",
    undefined,
    new Set(),
    0,
  );
  const fetches = Object.fromEntries(
    collectFetches(plan.node).map((fetch) => [fetch.serviceName, fetch]),
  );
  const { products, inventory, reviews, accounts } = fetches;
  t.assert.deepStrictEqual(products.dependsOn, []);
  t.assert.deepStrictEqual(inventory.dependsOn, [products.id]);
  t.assert.deepStrictEqual(reviews.dependsOn, [products.id]);
  // authors only need the reviews, not the unrelated inventory sibling
  t.assert.deepStrictEqual(accounts.dependsOn, [reviews.id]);

  const query = await fs.readFile(
    path.join("fixture", "federation-example", "query.graphql"),
    "utf-8",
  );
  const batches = collectFetches(
    planner.plan(query, undefined, new Set(), 0).node,
  ).filter((fetch) => fetch.kind === "BatchFetch");
  t.assert.ok(batches.length > 0);
  for (const batch of batches) {
    t.assert.strictEqual(batch.completes[0], batch.id);
  }
});

for (const planMethod of PLAN_METHODS) {
  it(`should expose entity reuse only when enabled in ${planMethod}`, async (t) => {
    const fixture = path.join("fixture", "federation-example");
    const supergraph = await fs.readFile(path.join(fixture, "supergraph.graphql"), "utf-8");
    const singleQuery = "{ users { id label: name reviews { author { label: name } } } }";
    const batchQuery = await fs.readFile(path.join(fixture, "query.graphql"), "utf-8");
    const planFetches = async (planner: QueryPlanner, query: string) =>
      collectFetches((await planner[planMethod](query, undefined, new Set(), 0)).node);

    const enabled = new QueryPlanner(supergraph, { entityReuse: true });
    // the nested author can copy the aliased name from a matching user in the root list
    const single = await planFetches(enabled, singleQuery);
    t.assert.deepStrictEqual(
      single.flatMap((fetch) => "entityReuse" in fetch ? [fetch.entityReuse] : []),
      [{
        sources: [[{ Field: "users" }, "@"]],
        copy: [{
          kind: "InlineFragment",
          typeCondition: "User",
          selections: [{ kind: "Field", name: "name", alias: "label" }],
        }],
      }],
    );

    // the inventory batch waits for the earlier inventory call that can fill its source
    const batched = await planFetches(enabled, batchQuery);
    const inventory = batched.find(
      (fetch) => fetch.kind === "Fetch" && fetch.serviceName === "inventory",
    );
    const batch = batched.find(
      (fetch) => fetch.kind === "BatchFetch" && fetch.serviceName === "inventory",
    );
    t.assert.ok(batch.dependsOn.includes(inventory.id));
    t.assert.deepStrictEqual(batch.entityBatch.aliases[0].entityReuse, {
      sources: [[{ Field: "topProducts" }, "@"]],
      copy: [{
        kind: "InlineFragment",
        typeCondition: "Product",
        selections: [
          { kind: "Field", name: "inStock" },
          { kind: "Field", name: "shippingEstimate" },
        ],
      }],
    });
    t.assert.ok(!("entityReuse" in batch));

    const defaults = new QueryPlanner(supergraph);
    for (const query of [singleQuery, batchQuery]) {
      for (const fetch of await planFetches(defaults, query)) {
        t.assert.ok(!("entityReuse" in fetch));
        for (const alias of fetch.entityBatch?.aliases ?? []) {
          t.assert.ok(!("entityReuse" in alias));
        }
      }
    }
  });
}

it("should limit context groups per request with the alias limits", async (t) => {
  const supergraph = (fixture: string) =>
    fs.readFile(`../../bin/router/fixture/tests/${fixture}.supergraph.graphql`, "utf-8");
  const contextual = (planner: QueryPlanner, query: string) =>
    collectFetches(planner.plan(query, undefined, new Set(), 0).node).filter(
      (fetch) =>
        fetch.contextVariables ||
        fetch.entityBatch?.aliases.some((alias: any) => alias.contextVariables),
    );

  const basic = await supergraph("context-basic");
  const query = "{ users { txs { amount } } }";
  // no limit, every group goes in one request
  const [unlimited] = contextual(new QueryPlanner(basic), query);
  t.assert.strictEqual(unlimited.kind, "Fetch");
  t.assert.ok(!("maxContextGroups" in unlimited));
  const [global] = contextual(new QueryPlanner(basic, { maxAliasesPerRequest: 15 }), query);
  t.assert.strictEqual(global.maxContextGroups, 15);
  const [overridden] = contextual(
    new QueryPlanner(basic, {
      maxAliasesPerRequest: 15,
      subgraphMaxAliasesPerRequest: { a: 4 },
    }),
    query,
  );
  t.assert.strictEqual(overridden.maxContextGroups, 4);
  // fetches without context variables have no limit to follow
  for (const fetch of collectFetches(
    new QueryPlanner(basic, { maxAliasesPerRequest: 15 }).plan(query, undefined, new Set(), 0)
      .node,
  )) {
    t.assert.strictEqual("maxContextGroups" in fetch, !!fetch.contextVariables);
  }

  // a non-null contextual argument can't be aliased per group, so one request per group
  const [nonNull] = contextual(
    new QueryPlanner(await supergraph("context-non-null")),
    "{ viewer { ... on User { txs { amount } } } }",
  );
  t.assert.strictEqual(nonNull.maxContextGroups, 1);

  // every group repeats all aliases of a batch
  const duck = await supergraph("context-shared-duck");
  const duckQuery = "{ foo { u { field } } bar { u { field } } }";
  const [unlimitedBatch] = contextual(new QueryPlanner(duck), duckQuery);
  t.assert.strictEqual(unlimitedBatch.kind, "BatchFetch");
  t.assert.strictEqual(unlimitedBatch.entityBatch.aliases.length, 2);
  t.assert.ok(!("maxContextGroups" in unlimitedBatch));
  const [batch] = contextual(new QueryPlanner(duck, { maxAliasesPerRequest: 15 }), duckQuery);
  t.assert.strictEqual(batch.maxContextGroups, 7);

  t.assert.throws(() => new QueryPlanner(basic, { maxAliasesPerRequest: -1 }), {
    message: "maxAliasesPerRequest must be an integer from 0 to 4294967295, got -1",
  });
  t.assert.throws(
    () => new QueryPlanner(basic, { subgraphMaxAliasesPerRequest: { a: 1.5 } }),
    { message: "subgraphMaxAliasesPerRequest.a must be an integer from 0 to 4294967295, got 1.5" },
  );
});

it("should expose each subgraph's resolvable entity keys", async (t) => {
  const supergraph = await fs.readFile(
    "../../bin/router/fixture/tests/keys-mashup.supergraph.graphql",
    "utf-8",
  );
  // `A` has four keys in each subgraph, only the resolvable one counts, with its top-level fields
  t.assert.deepStrictEqual(new QueryPlanner(supergraph).entityKeys, {
    a: { A: [["id"]] },
    b: { A: [["id", "compositeId"]], B: [["id"]] },
  });

  const typenameKeyed = new QueryPlanner(/* GraphQL */ `
    enum join__Graph {
      CONTENT @join__graph(name: "content", url: "")
      PETSEARCH @join__graph(name: "petsearch", url: "")
    }
    type Query @join__type(graph: CONTENT) {
      favoritesPage: FavoritesPage @join__field(graph: CONTENT)
    }
    type FavoritesPage
      @join__type(graph: CONTENT, key: "__typename")
      @join__type(graph: PETSEARCH, key: "__typename") {
      title: String @join__field(graph: CONTENT)
      petCount: Int @join__field(graph: PETSEARCH)
    }
  `);
  // a key of `__typename` alone has no fields
  t.assert.deepStrictEqual(typenameKeyed.entityKeys, {
    content: { FavoritesPage: [[]] },
    petsearch: { FavoritesPage: [[]] },
  });
});

it("should expose possible types of interfaces and unions", async (t) => {
  const supergraph = await fs.readFile(
    "../../bin/router/fixture/tests/abstract-types.supergraph.graphql",
    "utf-8",
  );
  t.assert.deepStrictEqual(new QueryPlanner(supergraph).possibleTypes, {
    Product: ["Book", "Magazine"],
    PublisherType: ["Agency", "Group", "Self"],
    Similar: ["Book", "Magazine"],
  });
});

it("should order root mutation fields with dependencies", async (t) => {
  const supergraph = await fs.readFile(
    "../../bin/router/fixture/tests/mutations.supergraph.graphql",
    "utf-8",
  );
  const plan = new QueryPlanner(supergraph).plan(
    `mutation {
      addProduct(input: { name: "new", price: 599.99 }) { isExpensive }
      five: add(num: 5)
      ten: multiply(by: 2)
    }`,
    undefined,
    new Set(),
    0,
  );
  const [addProduct, isExpensive, five, ten] = collectFetches(plan.node);
  t.assert.deepStrictEqual(addProduct.dependsOn, []);
  t.assert.deepStrictEqual(isExpensive.dependsOn, [addProduct.id]);
  // the next field waits for every fetch of the ones before it, entity calls included
  t.assert.deepStrictEqual(five.dependsOn, [addProduct.id, isExpensive.id]);
  t.assert.deepStrictEqual(ten.dependsOn, [addProduct.id, isExpensive.id, five.id]);
});

it("should expose the response projection", async (t) => {
  const planner = new QueryPlanner(/* GraphQL */ `
    enum join__Graph {
      PETS @join__graph(name: "pets", url: "")
    }
    type Query @join__type(graph: PETS) {
      owner: Owner
    }
    type Owner @join__type(graph: PETS) {
      grid: [[Int!]]!
      pets: [Pet!]
      favorite: Animal
    }
    interface Pet @join__type(graph: PETS) {
      name: String!
    }
    type Dog implements Pet
      @join__type(graph: PETS)
      @join__implements(graph: PETS, interface: "Pet") {
      name: String!
      breed: Breed
    }
    type Cat implements Pet
      @join__type(graph: PETS)
      @join__implements(graph: PETS, interface: "Pet") {
      name: String!
      lives: Int
    }
    union Animal
      @join__type(graph: PETS)
      @join__unionMember(graph: PETS, member: "Dog")
      @join__unionMember(graph: PETS, member: "Cat") = Dog | Cat
    enum Breed @join__type(graph: PETS) {
      LAB
      POODLE
    }
  `);
  const plan = planner.plan(
    `query ($withPets: Boolean!) {
      owner {
        __typename
        grid
        pets @include(if: $withPets) {
          name
          ... on Dog { kind: breed }
          ... on Cat { lives }
        }
        favorite { ... on Dog { breed } }
      }
    }`,
    undefined,
    new Set(),
    0,
  );
  t.assert.snapshot(plan.projection);
});

/** `computedVariables` worked out from the client's, as `query-plan.d.ts` says */
function withComputed(plan: any, variables: Record<string, unknown>) {
  const all: Record<string, unknown> = { ...variables };
  for (const [name, { notAll }] of Object.entries<any>(plan.computedVariables ?? {})) {
    all[name] = !Object.entries(notAll).every(([v, want]) => (variables[v] === true) === want);
  }
  return all;
}

class Null extends Error {}

/** The response the projection writes from merged `data`, as `query-plan.d.ts` says */
function project(plan: any, data: any, variables: Record<string, unknown>) {
  const vars = withComputed(plan, variables);
  const errors: string[] = [];
  const holds = (cond?: Record<string, boolean>) =>
    !cond || Object.entries(cond).every(([v, want]) => (vars[v] === true) === want);
  const typeOf = (selection: any, value: any) => {
    if (selection.objectType) return selection.objectType;
    const name = value.__typename;
    if (selection.possibleTypes?.includes(name)) return name;
    if (name !== undefined && name === selection.abstractType) return name;
    return undefined;
  };
  const object = (fields: any[], type: string, source: any) => {
    const out: Record<string, unknown> = {};
    for (const field of fields) {
      if (field.parentTypes && !field.parentTypes.includes(type)) continue;
      if (!holds(field.if)) continue;
      if (field.key in out) continue;
      if (field.kind === "typename") {
        out[field.key] = type;
        continue;
      }
      const at = field.from.find((key: string) => key in source);
      out[field.key] = value(field, at === undefined ? null : source[at], 0);
    }
    return out;
  };
  const value = (field: any, v: any, level: number): unknown => {
    const nonNull = field.nonNull[level];
    const nullHere = () => {
      if (nonNull) throw new Null();
      return null;
    };
    if (v === null || v === undefined) return nullHere();
    if (level < field.nonNull.length - 1) {
      if (!Array.isArray(v)) return nullHere();
      try {
        return v.map((item) => value(field, item, level + 1));
      } catch (e) {
        if (!(e instanceof Null)) throw e;
        return nullHere();
      }
    }
    switch (field.kind) {
      case "enum":
        if (typeof v === "string" && field.enumValues.includes(v)) return v;
        errors.push("Value is not a valid enum value");
        return nullHere();
      case "object": {
        if (typeof v !== "object" || Array.isArray(v) || !field.selection) return nullHere();
        const type = typeOf(field.selection, v);
        if (type === undefined) return nullHere();
        try {
          return object(field.selection.fields, type, v);
        } catch (e) {
          if (!(e instanceof Null)) throw e;
          return nullHere();
        }
      }
      default:
        return v;
    }
  };
  let out: unknown;
  try {
    out = object(plan.projection.fields, plan.projection.rootType, data);
  } catch (e) {
    if (!(e instanceof Null)) throw e;
    out = null;
  }
  return { data: out, errors };
}

it("should write responses like the router", async (t) => {
  // the router's own e2e cases (`repeated_mutation_field_e2e_tests`), same data and responses
  const planner = new QueryPlanner(
    await fs.readFile(path.join("..", "..", "e2e", "supergraph-mutations.graphql"), "utf-8"),
  );
  const plan = planner.plan(
    `mutation ($a0: Boolean!, $b0: Boolean!, $a1: Boolean!, $b1: Boolean!) {
      create: addProduct(input: { name: "new", price: 1 }) @include(if: $a0) @skip(if: $b0) { name }
      c0: add(num: 0)
      create: addProduct(input: { name: "new", price: 1 }) @include(if: $a1) @skip(if: $b1) { price }
      c1: add(num: 1)
      create: addProduct(input: { name: "new", price: 1 }) { id }
    }`,
    undefined,
    new Set(),
    0,
  );

  const offFirst = { a0: true, b0: true, a1: false, b1: false };
  const computed = withComputed(plan, offFirst);
  t.assert.strictEqual(computed.__none_0, true);
  t.assert.strictEqual(computed.__none_1, true);
  t.assert.strictEqual(
    JSON.stringify(project(plan, { create: { id: "p1" }, c0: 1, c1: 1 }, offFirst).data),
    '{"c0":1,"c1":1,"create":{"id":"p1"}}',
  );

  const onFirst = { a0: true, b0: false, a1: true, b1: false };
  t.assert.strictEqual(withComputed(plan, onFirst).__none_0, false);
  t.assert.strictEqual(
    JSON.stringify(
      project(plan, { create: { name: "new", price: 1, id: "p1" }, c0: 1, c1: 1 }, onFirst).data,
    ),
    '{"create":{"name":"new","price":1,"id":"p1"},"c0":1,"c1":1}',
  );
});

it("should write abstract types, enums and nulls like the router", async (t) => {
  const planner = new QueryPlanner(/* GraphQL */ `
    enum join__Graph {
      PETS @join__graph(name: "pets", url: "")
    }
    type Query @join__type(graph: PETS) {
      pets: [Pet!]
      favorite: Animal
    }
    interface Pet @join__type(graph: PETS) {
      name: String!
    }
    type Dog implements Pet
      @join__type(graph: PETS)
      @join__implements(graph: PETS, interface: "Pet") {
      name: String!
      breed: Breed
    }
    type Cat implements Pet
      @join__type(graph: PETS)
      @join__implements(graph: PETS, interface: "Pet") {
      name: String!
      lives: Int
    }
    union Animal
      @join__type(graph: PETS)
      @join__unionMember(graph: PETS, member: "Dog")
      @join__unionMember(graph: PETS, member: "Cat") = Dog | Cat
    enum Breed @join__type(graph: PETS) {
      LAB
      POODLE
    }
  `);
  const plan = planner.plan(
    `{
      pets { __typename name ... on Dog { kind: breed } ... on Cat { lives } }
      favorite { ... on Dog { breed } }
    }`,
    undefined,
    new Set(),
    0,
  );
  const write = (data: any) => JSON.stringify(project(plan, data, {}));

  t.assert.strictEqual(
    write({
      pets: [
        { __typename: "Dog", name: "Rex", kind: "LAB", lives: 9 },
        { __typename: "Cat", name: "Tom", lives: 9 },
      ],
      favorite: { __typename: "Dog", breed: "POODLE" },
    }),
    '{"data":{"pets":[{"__typename":"Dog","name":"Rex","kind":"LAB"},{"__typename":"Cat","name":"Tom","lives":9}],"favorite":{"breed":"POODLE"}},"errors":[]}',
  );
  // an invalid enum value is null with an error, a type it can't tell is null too
  t.assert.strictEqual(
    write({
      pets: [{ __typename: "Dog", name: "Rex", kind: "CAT" }],
      favorite: { __typename: "Bird" },
    }),
    '{"data":{"pets":[{"__typename":"Dog","name":"Rex","kind":null}],"favorite":null},"errors":["Value is not a valid enum value"]}',
  );
  // a null `name!` nulls its pet, and a null pet in `[Pet!]` nulls the list
  t.assert.strictEqual(
    write({ pets: [{ __typename: "Cat", name: null }], favorite: null }),
    '{"data":{"pets":null,"favorite":null},"errors":[]}',
  );
});

it("should tell which overrides a plan depends on", async (t) => {
  const planner = new QueryPlanner(`
    enum join__Graph { A @join__graph(name: "a", url: "http://a") B @join__graph(name: "b", url: "http://b") }
    type Query @join__type(graph: A) @join__type(graph: B) {
      plain: Int @join__field(graph: A)
      price: Int @join__field(graph: A, overrideLabel: "x") @join__field(graph: B, override: "a", overrideLabel: "x")
      cost: Int @join__field(graph: A, overrideLabel: "percent(20)") @join__field(graph: B, override: "a", overrideLabel: "percent(20)")
      product: Product @join__field(graph: A)
    }
    type Product @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
      id: ID!
      name: String @join__field(graph: A, overrideLabel: "y") @join__field(graph: B, override: "a", overrideLabel: "y")
    }
  `);
  const overridesOf = (query: string, labels: string[] = []) =>
    planner.plan(query, undefined, new Set(labels), 50).overrides;

  t.assert.equal(overridesOf("{ plain }", ["x"]), undefined);
  t.assert.equal(overridesOf("{ product { id } }"), undefined);
  for (const labels of [[], ["x"], ["y"]]) {
    t.assert.deepEqual(overridesOf("{ price }", labels), { labels: ["x"], percentages: [] });
    t.assert.deepEqual(overridesOf("{ cost product { name } }", labels), { labels: ["y"], percentages: [20] });
  }
});

describe("operations nobody validated", () => {
  const error = (message: string) => ({ message: `Failed to plan query: ${message}` });
  const cycle = error("Cannot spread a fragment within itself.");
  const undeclared = error("an @include or @skip uses a variable the operation doesn't declare");
  const clash = error("nothing can fetch some of the fields");

  const cases = [
    ["provides-on-interface", "{ book { ...F } } fragment F on Book { id ...F }", cycle],
    ["provides-on-interface", "{ book { ...F } } fragment F on Book { ...G } fragment G on Book { id ...F }", cycle],
    ["provides-on-interface", "{ book { id @include(if: $c) } }", undeclared],
    ["provides-on-interface", "query A { book { id @skip(if: $c) } } query B($c: Boolean!) { book { id @skip(if: $c) } }", undeclared, "A"],
    [
      "mutation-stops-on-null",
      `mutation ($d: Boolean!) {
        multiply(by: 2)
        x: multiply(by: 0) @skip(if: $c)
        y: multiply(by: 2)
        y: multiply(by: 2) @skip(if: $d)
        x: multiply(by: 2)
      }`,
      undeclared,
    ],
    ["provides-on-interface", "{ book { animals { id id: name } } }", clash],
  ] as const;
  for (const planMethod of PLAN_METHODS) {
    for (const [fixture, query, message, name] of cases) {
      it(`should throw from ${planMethod}: ${query.replace(/\s+/g, " ")}`, async (t) => {
        const planner = new QueryPlanner(
          await fs.readFile(`../../bin/router/fixture/tests/${fixture}.supergraph.graphql`, "utf-8"),
        );
        const plan = async (query: string, name?: string) => planner[planMethod](query, name, new Set(), 0);
        await t.assert.rejects(plan(query, name), message);
        // the process and the planner are fine
        await t.assert.doesNotReject(plan("query ($c: Boolean!) { __typename @include(if: $c) }"));
      });
    }
  }

  it("should plan declared variables in every kind of condition", async (t) => {
    const planner = new QueryPlanner(
      await fs.readFile("../../bin/router/fixture/tests/mutation-stops-on-null.supergraph.graphql", "utf-8"),
    );
    const query = `mutation B($d: Boolean!, $c: Boolean!) {
      multiply(by: 2)
      x: multiply(by: 0) @skip(if: $c)
      y: multiply(by: 2)
      y: multiply(by: 2) @skip(if: $d)
      x: multiply(by: 2)
    }`;
    const plan: any = planner.plan(`query A { __typename } ${query}`, "B", new Set(), 0);
    t.assert.ok(Object.keys(plan.computedVariables).length > 0);
  });
});
