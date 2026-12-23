export interface QueryPlan {
  kind: "QueryPlan";
  node?: PlanNode;
  /**
   * Boolean variables the router works out from the client's ones, by name. The plan uses
   * them like the client's own: in fetch operations and their `variableUsages`, in `runIf`,
   * and in the projection's `if`. Work them out before running the plan and add them to the
   * variables.
   */
  computedVariables?: Record<string, ComputedVariable>;
  /** How the router writes the response out of the data the fetches brought. */
  projection: ResponseProjection;
  /** The progressive overrides that decide which plan a request gets, missing when it's always this one. */
  overrides?: PlanOverrides;
}

/**
 * The progressive overrides the planner had to know about for a plan. A request gets the same plan
 * when the same ones of these are on for it, whatever other labels it has. With another one on or off
 * the plan can be different, and can depend on other overrides too.
 */
export interface PlanOverrides {
  /** Labels, each is on when it's one of the `activeLabels`. */
  labels: string[];
  /** Percentages, each is on when the `percentageValue` is below it. */
  percentages: number[];
}

/**
 * `true` unless every variable in `notAll` has its value there. A variable the client didn't
 * send reads as its default when that's a literal Boolean, else `false`. Only `true` counts as
 * `true`.
 */
export interface ComputedVariable {
  notAll: Record<string, boolean>;
}

/**
 * The response the operation gets, written out of the data the fetches brought, merged into
 * one tree the way the plan's `Flatten` paths say.
 *
 * `data` is the root object written from the root data object, its type `rootType`. An object
 * of type `T` is written from a data object by going through `fields` in order. For each field:
 *
 * 1. It's left out when `parentTypes` is there and doesn't have `T`, or when `if` doesn't hold.
 * 2. It's left out when its `key` is already written in this object. A key may be listed in
 *    several places, under different conditions: the first one that holds is where it goes.
 * 3. Otherwise `key` is written with the value read from the data object at the first key of
 *    `from` it has (`null` when it has none), written by `kind`:
 *    - `typename`: `T`, whatever the data says. It reads nothing.
 *    - `scalar`: the value as it is.
 *    - `enum`: the value when it's a string of `enumValues`. Otherwise `null`, with the error
 *      "Value is not a valid enum value".
 *    - `object`: an object written from `selection` when the value is an object whose type
 *      it can tell, otherwise `null`.
 *
 * A field whose type is a list holds lists, one level per `nonNull` entry past the first: a
 * value that isn't a list where a list goes is `null`, and each item is written like the
 * field, one level down. `nonNull[0]` is the field, `nonNull[i]` the items `i` levels down. A
 * `null` written where `nonNull` says non-null makes the list or object holding it `null`
 * instead, up to the nearest nullable one. When that reaches the root, `data` is `null`.
 */
export interface ResponseProjection {
  /** The operation's root type, the type of the root data object. */
  rootType: string;
  fields: ProjectionField[];
}

export interface ProjectionField {
  /** The response key it's written under. */
  key: string;
  kind: "typename" | "scalar" | "enum" | "object";
  /**
   * The keys the value can be at in the data object, the first one it has wins. Besides the
   * response key, a field the planner aliased per object type (`name__Dog`) has its alias
   * here; an object has only the key of its own type. Empty when no fetch brings the field:
   * then it's always `null`. Missing for a `typename` field.
   */
  from?: string[];
  /** Whether the field, then the items of each list level, are non-null, from the outside in. */
  nonNull: boolean[];
  /** Holds when every variable has its value here, see `ComputedVariable` for the reading. */
  if?: Record<string, boolean>;
  /** The object types it's written for, every type when missing. */
  parentTypes?: string[];
  /** For an `enum` field, the values it may have. */
  enumValues?: string[];
  /** For an `object` field, missing when its value is always `null`. */
  selection?: ProjectionSelection;
}

/**
 * The fields of an object field's value, and how to tell its type `T`: `objectType` when it's
 * there. Otherwise the data's `__typename` when it's one of `possibleTypes`, or `abstractType`
 * when `__typename` names that (a subgraph with an interface object sends the interface's own
 * name). The value is `null` when its type can't be told this way.
 */
export interface ProjectionSelection {
  /** The only type the value can be: no need to read `__typename`. */
  objectType?: string;
  possibleTypes?: string[];
  abstractType?: string;
  fields: ProjectionField[];
}

export type PlanNode =
  | FetchNode
  | BatchFetchNode
  | SequenceNode
  | ParallelNode
  | FlattenNode
  | SubscriptionNode
  | DeferNode;

/**
 * A fetch's number in its plan. Fetches name the fetches they wait for by it, in `dependsOn`.
 * It's not the fetch's position in the plan.
 */
export type FetchId = number;

export interface FetchNode {
  kind: "Fetch";
  serviceName: string;
  variableUsages?: string[];
  operationKind?: "query" | "mutation" | "subscription";
  operation: string;
  customScalarPaths?: CustomScalarPaths;
  requires?: RequiresSelection[];
  /** Where the entity data may already be available, when entity reuse is enabled. */
  entityReuse?: EntityReuse;
  inputRewrites?: InputRewrite[];
  outputRewrites?: OutputRewrite[];
  contextRewrites?: KeyRenamer[];
  contextVariables?: string[];
  /** The fetch runs when any of these holds, always when missing. */
  runIf?: ConditionGroup[];
  /** The deferred part the fetch is for, missing for the primary part. */
  defer?: number;
  id: FetchId;
  /**
   * The fetches whose data this fetch reads, it can start once they're all done. Empty for a
   * fetch that reads nothing another fetch brings, like a root fetch. An id merged into a
   * batch fetch stands for that batch, see `BatchFetchNode.completes`.
   */
  dependsOn: FetchId[];
  /**
   * The most groups of context values one request of this fetch may carry, at least 1, from the
   * `maxAliasesPerRequest` options. Put up to this many groups in one request, each under its own
   * aliases, and send as many requests as it takes. 1 means one request per group, without
   * aliasing. The planner already checked that the operation can be aliased per group, so the
   * executor doesn't have to. Only on fetches with `contextVariables`, missing on those when there
   * is no limit, so every group goes in one request.
   */
  maxContextGroups?: number;
}

/**
 * The response paths, under the fetch's response data, that hold custom scalar values.
 * A `terminal` path is a custom scalar itself.
 */
export interface CustomScalarPaths {
  children?: Record<string, CustomScalarPaths>;
  terminal?: boolean;
}

/** Holds when every `includeIf` variable is `true` and no `skipIf` one is. */
export interface ConditionGroup {
  includeIf?: string[];
  skipIf?: string[];
}

export interface BatchFetchNode {
  kind: "BatchFetch";
  serviceName: string;
  variableUsages?: string[];
  operationKind?: "query" | "mutation" | "subscription";
  operation: string;
  customScalarPaths?: CustomScalarPaths;
  entityBatch: EntityBatch;
  /** The deferred part the batch is for, missing for the primary part. */
  defer?: number;
  /** The first of the ids in `completes`. */
  id: FetchId;
  /** What the fetches merged into this batch waited for, without those fetches themselves. */
  dependsOn: FetchId[];
  /**
   * Every fetch merged into this batch. A fetch that depends on any of them depends on the batch.
   */
  completes: FetchId[];
  /**
   * Like `FetchNode.maxContextGroups`, only on batches with an alias that has
   * `contextVariables`. A group repeats every alias of the batch, so the limit is
   * `maxAliasesPerRequest` divided by the number of aliases.
   */
  maxContextGroups?: number;
}

export interface EntityBatch {
  aliases: EntityBatchAlias[];
}

export interface EntityBatchAlias {
  alias: string;
  representationsVariableName: string;
  paths: FlattenNodePathSegment[][];
  requires: RequiresSelection[];
  /** Where this alias's entity data may already be available, when entity reuse is enabled. */
  entityReuse?: EntityReuse;
  inputRewrites?: InputRewrite[];
  outputRewrites?: OutputRewrite[];
  contextRewrites?: KeyRenamer[];
  contextVariables?: string[];
  /** Like `FetchNode.runIf`, an alias that's off sends no representations. */
  runIf?: ConditionGroup[];
}

/** Reuse a source only when its full representation matches the target and it has every field to copy. */
export interface EntityReuse {
  /** Paths to objects populated by direct or indirect dependencies of the fetch or batch. */
  sources: FlattenNodePathSegment[][];
  /** Fields to copy from the matching source instead of fetching them. */
  copy: RequiresSelection[];
}

export interface SubscriptionNode {
  kind: "Subscription";
  primary: FetchNode;
}

export type FetchNodePathSegment =
  | "Parent"
  | { TypenameEquals: string[] }
  | { Key: string };

export type FetchRewrite =
  | { ValueSetter: ValueSetter }
  | { KeyRenamer: KeyRenamer };

export type InputRewrite = FetchRewrite;
export type OutputRewrite = FetchRewrite;

export interface ValueSetter {
  path: FetchNodePathSegment[];
  setValueTo: string;
}

export interface KeyRenamer {
  path: FetchNodePathSegment[];
  renameKeyTo: string;
}

export interface InlineFragmentRequiresNode {
  kind: "InlineFragment";
  typeCondition: string;
  selections: RequiresSelection[];
  skipIf?: string;
  includeIf?: string;
}

export interface FieldRequiresNode {
  kind: "Field";
  name: string;
  alias?: string;
  selections?: RequiresSelection[];
  omitFromResponse?: boolean;
}

export type RequiresSelection = InlineFragmentRequiresNode | FieldRequiresNode;

export interface SequenceNode {
  kind: "Sequence";
  nodes: PlanNode[];
}

export interface ParallelNode {
  kind: "Parallel";
  nodes: PlanNode[];
}

export type FlattenNodePathSegment =
  | { Field: string }
  | { TypeCondition: string[] }
  | "@";

export interface FlattenNode {
  kind: "Flatten";
  path: FlattenNodePathSegment[];
  node: PlanNode;
}

export interface DeferNode {
  kind: "Defer";
  primary: DeferPrimary;
  deferred: DeferredNode[];
}

export interface DeferPrimary {
  subselection: string | null;
  node: PlanNode | null;
}

export interface DeferredNode {
  depends: DeferDependency[];
  label?: string;
  queryPath: string[];
  subselection?: string;
  node?: PlanNode;
}

export interface DeferDependency {
  id: string;
  deferLabel?: string;
}
