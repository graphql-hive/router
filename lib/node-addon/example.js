// how a user of @graphql-hive/router-query-planner picks between native and wasm.
// the code is the same either way, only env vars at startup change what gets loaded.
// the env vars are read once when the package is first imported, so set them before that.
//
// default, native on macos and glibc linux (x64, arm64), wasm everywhere else
// (windows, alpine/musl, old glibc, other archs):
//   node example.js
//
// force wasm even when native would work, falls back to native if wasm is missing:
//   NAPI_RS_FORCE_WASI=1 node example.js
//
// force wasm and throw if it can't be loaded, handy in ci to make sure wasm works:
//   NAPI_RS_FORCE_WASI=error node example.js
//
// use a specific native build instead of the bundled ones (wasm is still the fallback):
//   NAPI_RS_NATIVE_LIBRARY_PATH=/abs/path/to/hive_router_query_planner.node node example.js

import fs from "node:fs";
import { QueryPlanner } from "@graphql-hive/router-query-planner";

const supergraph = fs.readFileSync(
  "fixture/federation-example/supergraph.graphql",
  "utf-8",
);
const query = fs.readFileSync(
  "fixture/federation-example/query.graphql",
  "utf-8",
);

// same api for native and wasm, the user can't tell which one is running
const planner = new QueryPlanner(supergraph);
const plan = await planner.planAsync(query, undefined, new Set(), 0);

console.log(JSON.stringify(plan, null, 2));
