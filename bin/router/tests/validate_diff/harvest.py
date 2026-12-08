#!/usr/bin/env python3
# Pulls operations out of the repo for the differential test, writes validate_diff/ops.json.
#   - every test_operation_with_schema call in graphql-tools' rule tests, with its schema
#   - operations in the router's validation rule tests, paired with each schema in the file
#   - every string in e2e/src that looks like an operation, or a JSON body with a "query"
# Run from the repo root: python3 bin/router/tests/validate_diff/harvest.py
import glob
import json
import os
import re

ROOT = os.getcwd()
OUT = os.path.join(ROOT, "bin/router/tests/validate_diff/ops.json")


def lit_at(s, i):
    """Rust string literal starting at s[i], returns (value, end) or None."""
    if s.startswith("r", i):
        m = re.match(r'r(#*)"', s[i:])
        if not m:
            return None
        hashes = m.group(1)
        start = i + len(m.group(0))
        end = s.find('"' + hashes, start)
        return s[start:end], end + 1 + len(hashes)
    if s[i] != '"':
        return None
    out = []
    j = i + 1
    while j < len(s):
        c = s[j]
        if c == '"':
            return "".join(out), j + 1
        if c != "\\":
            out.append(c)
            j += 1
            continue
        n = s[j + 1]
        if n == "\n":
            j += 2
            while j < len(s) and s[j] in " \t\r\n":
                j += 1
            continue
        if n == "u":
            close = s.index("}", j)
            out.append(chr(int(s[j + 3 : close], 16)))
            j = close + 1
            continue
        out.append({"n": "\n", "t": "\t", "r": "\r", "0": "\0", "\\": "\\", '"': '"', "'": "'"}[n])
        j += 2
    return None


def skip_ws(s, i):
    while i < len(s):
        if s[i] in " \t\r\n,":
            i += 1
        elif s.startswith("//", i):
            i = s.index("\n", i)
        else:
            break
    return i


def all_literals(s):
    i = 0
    while i < len(s):
        if s.startswith("//", i):
            i = s.find("\n", i)
            if i < 0:
                return
            continue
        if s[i] == "'":
            # char literal or lifetime, step over it
            m = re.match(r"'(\\.|[^\\'])'", s[i:])
            i += len(m.group(0)) if m else 1
            continue
        if s[i] == '"' or (s[i] == "r" and re.match(r'r#*"', s[i:]) and not re.match(r"\w", s[i - 1])):
            r = lit_at(s, i)
            if r is None:
                return
            yield r[0]
            i = r[1]
            continue
        i += 1


def consts(s):
    out = {}
    for m in re.finditer(r"(?:static|const) (\w+): &str = ", s):
        r = lit_at(s, m.end())
        if r:
            out[m.group(1)] = r[0]
    return out


def call_args(s, name):
    for m in re.finditer(re.escape(name) + r"\(", s):
        i = skip_ws(s, m.end())
        args = []
        for _ in range(2):
            i = skip_ws(s, i)
            r = lit_at(s, i) if i < len(s) else None
            if r:
                args.append(("lit", r[0]))
                i = r[1]
                continue
            mm = re.match(r"&?(\w+)", s[i:])
            if not mm:
                break
            args.append(("ident", mm.group(1)))
            i += len(mm.group(0))
        yield args


OP_START = re.compile(r"^\s*(\{|query\b|mutation\b|subscription\b|fragment\b)")

cases = []
seen = set()


def add(op, schema, source):
    key = (op, schema)
    if key in seen:
        return
    seen.add(key)
    cases.append({"source": source, "schema": schema, "op": op})


schemas = {}
gt_rules = sorted(glob.glob("lib/graphql-tools/src/validation/rules/*.rs"))
test_utils = open("lib/graphql-tools/src/validation/test_utils.rs").read()
base = consts(test_utils)
schemas["TEST_SCHEMA"] = base["TEST_SCHEMA"] + base["INTROSPECTION_SCHEMA"]
router_rules = sorted(glob.glob("bin/router/src/pipeline/validation/*.rs"))

for path in gt_rules + router_rules:
    s = open(path).read()
    name = os.path.basename(path)[:-3]
    local = consts(s)
    for k, v in local.items():
        # rule tests append the introspection schema to whatever they pass
        schemas[f"{name}::{k}"] = v + base["INTROSPECTION_SCHEMA"]
    for args in call_args(s, "test_operation_with_schema"):
        if len(args) < 2 or args[0][0] != "lit":
            continue
        kind, val = args[1]
        if kind == "lit":
            key = f"{name}::inline{len(schemas)}"
            schemas[key] = val + base["INTROSPECTION_SCHEMA"]
        elif val in local:
            key = f"{name}::{val}"
        elif val in base:
            key = val
        else:
            continue
        add(args[0][1], key, name)
    if path in gt_rules:
        # operations passed through a helper: against the file's schemas, or the shared one
        taken = {c["op"] for c in cases if c["source"] == name}
        keys = [f"{name}::{k}" for k in local] or ["TEST_SCHEMA"]
        for lit in all_literals(s):
            if OP_START.match(lit) and lit not in taken:
                for key in keys:
                    add(lit, key, name)
        continue
    # the router's rule tests keep schemas and operations in plain strings
    file_schemas = []
    for lit in all_literals(s):
        if not OP_START.match(lit) and re.search(r"\btype\s+\w+", lit):
            key = f"{name}::schema{len(schemas)}"
            schemas[key] = lit
            file_schemas.append(key)
    for lit in all_literals(s):
        if OP_START.match(lit):
            for key in file_schemas:
                add(lit, key, name)

# e2e and other operations, checked against every e2e supergraph by the test
for path in sorted(glob.glob("e2e/src/**/*.rs", recursive=True)):
    for lit in all_literals(open(path).read()):
        try:
            body = json.loads(lit)
        except Exception:
            if OP_START.match(lit):
                add(lit, "e2e", path)
            continue
        if isinstance(body, dict) and isinstance(body.get("query"), str):
            add(body["query"], "e2e", path)

os.makedirs(os.path.dirname(OUT), exist_ok=True)
with open(OUT, "w") as f:
    json.dump({"schemas": schemas, "cases": cases}, f, indent=1, ensure_ascii=False)
print(len(schemas), "schemas,", len(cases), "cases")
