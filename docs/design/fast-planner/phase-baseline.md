# Cold request phases: baseline (2026-12-09, kamil-fast-port @ 329df1ffc)

`bin/router/examples/phase_timing.rs` (local, not committed), bench-fast profile, best of 30
(wfg: 10 for SPLIT). Default config, no plugins: the pipeline takes the normalization shortcut.
Rerun: `cargo build --profile bench-fast -p hive-router --example phase_timing`, then from
`bin/router`: `FULL_NORM=1 SPLIT=1 phase_timing <sdl> <query>...`

Columns (µs):
- parse: planner-lexer document parse (`validation::fast::parse`), parse stage
- to_gt: that document converted to graphql-tools
- parse_id: minify + hive-sdk normalize + minify + md5 (usage reporting id), parse stage
- v_parse: validation parses the text again (same parser, same cost as parse)
- validate: the rules
- skip_norm: shortcut normalization: `client_document` (router AST) + `ProjectionPlan::from_document`
- chk_plan: `fast.plan` builds an old `QueryPlan` only to see it can plan
- program: plan stage, `fast.program` (planner parse + plan + print + build)
- qp_op: the planner's own parse alone, inside program

| query | parse | to_gt | parse_id | v_parse | validate | skip_norm | chk_plan | program | TOTAL | qp_op |
|---|---|---|---|---|---|---|---|---|---|---|
| bench/operation | 2.3 | 3.9 | 23.0 | 2.3 | 8.9 | 23.2 | 148.5 | 65.9 | 278.0 | 6.5 |
| grafbase-many-plans | 39.9 | 116.8 | 842.4 | 39.9 | 171.8 | 394.2 | 3110.2 | 2396.1 | 7111.3 | 143.4 |
| bfg/operation-1 | 19.3 | 43.0 | 243.9 | 19.3 | 112.5 | 302.6 | 699.0 | 391.2 | 1830.9 | 75.7 |
| bfg/operation-2 | 57.4 | 133.7 | 778.8 | 57.4 | 370.4 | 2035.7 | 1681.6 | 912.1 | 6027.1 | 195.8 |
| wfg/query-1 | 90.0 | 202.0 | 1045.4 | 90.0 | 1643.5 | 128008.1 | 12486.1 | 6275.6 | 149840.8 | 301.7 |
| wfg/query-2 | 101.9 | 221.7 | 1010.5 | 101.9 | 2684.5 | 122024.4 | 10762.5 | 1228.2 | 138135.7 | 429.8 |
| wfg/mutation-1 | 92.0 | 204.9 | 1018.6 | 92.0 | 1633.0 | 147687.1 | 12042.5 | 6823.0 | 169593.1 | 302.9 |

Full normalization (the path with plugins or auth rules), for reference: bench 25.5, grafbase
415.5, bfg1 346.2, bfg2 1782.8, wfg q1 564318, wfg q2 154884, wfg m1 552574.

skip_norm split:
| query | client_document | projection | minify | hive_normalize | check plan |
|---|---|---|---|---|---|
| wfg/query-1 | 208.1 | 128509.2 | 116.8 | 686.2 | 11889.6 |
| wfg/query-2 | 210.7 | 119639.6 | 114.8 | 664.2 | 10703.4 |
| bfg/operation-2 | 123.2 | 1867.2 | 74.1 | 548.8 | 1693.7 |

Notes:
- The old `ProjectionPlan` is ~85% of a cold wfg request, and the fast pipeline only reads it for
  operations it answers locally (introspection only) and in authorization's rewrite.
- The check plan costs more than the real program on every query.
- Parsing itself is small: 3 parses of the text (parse, v_parse, qp_op) are 1–3% of the total.

## After dropping the projection plan and check plan from the shortcut

skip_norm is now `client_document` only (plus string checks for `@defer`, literal `if:` and
subscriptions, which take the full path as before); chk_plan is gone.

| query | parse | to_gt | parse_id | v_parse | validate | skip_norm | program | TOTAL | before |
|---|---|---|---|---|---|---|---|---|---|
| bench/operation | 2.0 | 3.6 | 20.5 | 2.0 | 8.0 | 3.6 | 59.5 | 99.2 | 278.0 |
| grafbase-many-plans | 41.5 | 121.0 | 840.0 | 41.5 | 171.5 | 109.8 | 2373.1 | 3698.3 | 7111.3 |
| bfg/operation-1 | 19.8 | 44.5 | 246.4 | 19.8 | 113.3 | 47.7 | 394.5 | 885.9 | 1830.9 |
| bfg/operation-2 | 58.3 | 138.0 | 782.3 | 58.3 | 369.7 | 127.3 | 915.8 | 2449.7 | 6027.1 |
| wfg/query-1 | 87.7 | 205.2 | 1045.0 | 87.7 | 1658.3 | 207.4 | 6071.3 | 9362.6 | 149840.8 |
| wfg/query-2 | 96.0 | 217.0 | 1010.1 | 96.0 | 2727.5 | 220.2 | 1224.8 | 5591.6 | 138135.7 |
| wfg/mutation-1 | 86.5 | 200.2 | 1019.1 | 86.5 | 1628.1 | 203.0 | 6745.2 | 9968.5 | 169593.1 |

## After merging the parsers (one parse per new text)

The validator's document parser is the only parser (`query_planner/planner/doc.rs`); the planner
builds its tables from it (`op::from_doc`, fixed-size hash-consing keys for fields and inline
fragments). The parse stage keeps its parse (`doc::Parsed`) for this request: validation and the
plan stage read it instead of parsing again. Alternating A/B with the build before, best of 50,
machine under load from other work (load avg 8–12), second round:

| query | total before | total after | planner parse before | from shared doc | op::parse from text |
|---|---|---|---|---|---|
| bench/operation | 94.8 | 90.6 | 5.7 | 3.9 | 5.9 |
| grafbase-many-plans | 3588.0 | 3501.6 | 144.4 | 77.0 | 117.9 |
| bfg/operation-1 | 887.3 | 832.8 | 75.8 | 43.3 | 65.1 |
| bfg/operation-2 | 2451.1 | 2300.7 | 196.7 | 111.8 | 174.8 |
| wfg/query-1 | 9356.8 | 9183.1 | 298.5 | 182.4 | 282.8 |
| wfg/query-2 | 5601.5 | 5375.3 | 416.2 | 294.7 | 394.0 |
| wfg/mutation-1 | 9829.4 | 9650.6 | 290.2 | 176.0 | 273.6 |

qp_benches vs base: grafbase −2.3%, bfg1 −2.7%, bfg2 −6.0%, wfg m1 −3.9%, wfg q2 −7.2%,
abstract −4.4%, the rest no change (normalization/minification drifted −1 to −3% in the same run).
