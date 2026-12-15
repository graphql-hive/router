---
hive-console-sdk: patch
hive-router: patch
node-addon: patch
hive-apollo-router-plugin: patch
---

Report the input type of an empty input object in usage reports

An empty input object, passed as a literal (`filter: {}`) or, with `process_variables`, as a variable value, reported no input type. Hive Console could then show "No usage" for a schema change that breaks these operations, such as the input type becoming an enum or a required input field being added. Usage reports now include the input type, matching `@graphql-hive/core`. An operation whose only use of a type is an empty object gets a new hash in Hive Console Insights.
