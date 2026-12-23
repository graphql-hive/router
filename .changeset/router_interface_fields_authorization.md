---
hive-router: patch
---

# Fields selected through an interface need the rights of the objects behind it

With `@authenticated`, `@requiresScopes` or `@policy` on an object type or its field, but not on the interface, a client without the right could read the field through the interface:

```graphql
interface Node { id: ID! secret: String }
type Doc implements Node { id: ID! secret: String @authenticated }

{ node { secret } } # was returned, is now denied like `... on Doc { secret }`
```

An interface's field now also requires what its implementations do: the rules on their field and on the object types themselves. A client needs the rights for all of them, since the object can be any of them.

Current composition already writes these rules into the supergraph: `@theguild/federation-composition` since 0.21.0, Apollo's since 2.9.5, 2.10.4, 2.11.5 and 2.12.1 (GHSA-mx7m-j9xf-62hw). Such supergraphs behave as before. **With a supergraph from an older version, or one written by hand, requests that were answered before can now get `UNAUTHORIZED_FIELD_OR_TYPE`, or a 403 in `reject` mode.** To read only the types a client has the rights for, select the field in a fragment on them (`... on Img { secret }`).

A rule that only the interface has still doesn't apply to `... on Doc { secret }`. Put it on the object's field too.
