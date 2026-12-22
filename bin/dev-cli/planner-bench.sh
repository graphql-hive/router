#!/bin/sh
# Timing table for commit messages: parse+plan (parse is the normalization
# step), print, emitted fields and requests per operation, best of 200.
# usage: bin/dev-cli/fast-qp-bench.sh [fixture dir]
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
F=${1:-$ROOT/bin/router/fixture}
B=$ROOT/target/release/fast-qp
echo "op                parse+plan    print   fields  requests"
for o in wfg/query-1 wfg/query-2 wfg/mutation-1 bfg/operation-1 bfg/operation-2; do
  "$B" bench "$F/${o%/*}/supergraph.graphql" "$F/$o.graphql" --iters 200 |
    awk -v o="$o" '/headline/{t=$2} /^print/{p=$(NF-1)} /emitted/{f=$3} /^requests/{r=$2} END{printf "%-16s %8s ms %6s ms %7s %8s\n", o, t, p, f, r}'
done
