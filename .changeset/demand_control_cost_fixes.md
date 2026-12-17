---
hive-router: minor
---

# Demand control: configurable default costs and abstract type costing, and `@listSize` precedence

## `default_costs`

The costs used where the schema has no `@cost` can now be set. The defaults are the costs used so far:

```yaml
demand_control:
  default_costs:
    mutation: 10     # added once for every mutation sent to a subgraph, estimated cost only
    scalar: 0        # every scalar returned, `String`, `Int`, `Float`, `Boolean` and `ID` included
    enum: 0          # every enum value returned
    input_object: 1  # every input object passed as an argument
```

They apply to both the estimated and the actual cost, except `mutation`, which only adds to the estimate. `__typename` is always free.

## `@listSize` with both `slicingArguments` and `assumedSize`

A slicing argument the request gives now sets the list size, and `assumedSize` is used only when it gives none. Before, `assumedSize` won even when the request asked for fewer items, like `first: 5`.

A slicing argument the request leaves out, or passes as a variable it doesn't send, takes its schema default, like `items(first: Int = 10)`, and counts as given. So does a nested one, like `page.first` with `input Page { first: Int = 100 }` and `page: {}`. A list slicing argument given a single value, which GraphQL reads as a list of one, has a size of 1.

`requireOneSlicingArgument` (`true` unless set) is now checked on these fields too, on lists whose items cost nothing, like `[String!]!` with the default scalar cost, and on lists inside a list of size 0: a request has to give exactly one of the slicing arguments, or it's rejected. Set `requireOneSlicingArgument: false` to let a request give none, and cost the list as `assumedSize`.

## `abstract_types`

How fragments on a union or interface are costed can now be chosen, for both the estimated and the actual cost:

```yaml
demand_control:
  abstract_types: max # `sum` by default
```

- `sum` (default, the behavior so far): every fragment adds its fields, and a field selected twice counts twice.
- `max`: an object is of one concrete type, so the selection costs as much as its costliest type. A field selected both on the interface and in a fragment, like `type` in `geoLocation { type ... on Point { type coordinates } }`, is one field of the response and counts once.

With `max`,

```graphql
{
  payload {
    ... on StoreCreated { nameAllLocales { locale value } }
    ... on StoreNameSet { nameAllLocales { locale value } }
  }
}
```

counts `nameAllLocales` once, not twice.

## Union and interface type costs

A field returning a union or an interface now costs as much as the costliest of its types that has a `@cost`, like `CostlyA` in `union Result = CostlyA | Other` with `type CostlyA @cost(weight: 100)`. Types without `@cost` don't count, and it's 1 when none has one. Before, it was always 1. It applies to both modes and to both the estimated and the actual cost.

## Breaking changes

- A request that leaves out the slicing arguments of a `@listSize` field with both `slicingArguments` and `assumedSize` used to be costed as `assumedSize`. With `requireOneSlicingArgument` `true`, which it is unless set, it's now rejected. Set `requireOneSlicingArgument: false` on fields that should keep accepting it.
- A field returning a union or an interface whose types have a `@cost` costs more than before, see above.

## Fixes

- The actual cost of a fragment skipped with `@include(if:)` or `@skip(if:)` no longer counts its fields.
