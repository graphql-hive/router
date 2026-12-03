// shows which binding dist/index.js ends up loading for a given environment.
// mirrors the loader logic for the targets in package.json, it does not load anything.
// run with: node example.js

// the .node files we ship, from napi.targets in package.json
const shipped = new Set([
  "linux-x64-gnu",
  "linux-arm64-gnu",
  "darwin-x64",
  "darwin-arm64",
]);

function pick({ platform, arch, musl = false, nativeLoads = true, env = {} }) {
  // the loader builds exactly one native filename from platform/arch/libc
  let native = `${platform}-${arch}`;
  if (platform === "linux") native += musl ? "-musl" : "-gnu";
  if (platform === "win32") native += "-msvc";

  // native fails when the file is missing or when require throws (ex. glibc too old)
  const nativeOk = shipped.has(native) && nativeLoads;

  // wasm is only tried when native failed or when forced via env
  if (!nativeOk || env.NAPI_RS_FORCE_WASI) {
    return `wasm (hive_router_query_planner.wasi.cjs)`;
  }
  return `native (hive_router_query_planner.${native}.node)`;
}

const examples = [
  { name: "macos apple silicon", platform: "darwin", arch: "arm64" },
  { name: "macos intel", platform: "darwin", arch: "x64" },
  { name: "linux x64 (debian, ubuntu)", platform: "linux", arch: "x64" },
  { name: "linux arm64 (graviton)", platform: "linux", arch: "arm64" },
  { name: "alpine docker (musl)", platform: "linux", arch: "x64", musl: true },
  { name: "windows x64", platform: "win32", arch: "x64" },
  { name: "linux riscv64", platform: "linux", arch: "riscv64" },
  { name: "freebsd x64", platform: "freebsd", arch: "x64" },
  // the .node exists but fails to load, wasm silently takes over
  {
    name: "linux x64 with glibc < 2.28",
    platform: "linux",
    arch: "x64",
    nativeLoads: false,
  },
  {
    name: "macos arm64 + NAPI_RS_FORCE_WASI=1",
    platform: "darwin",
    arch: "arm64",
    env: { NAPI_RS_FORCE_WASI: "1" },
  },
];

for (const example of examples) {
  console.log(`${example.name.padEnd(40)} -> ${pick(example)}`);
}
