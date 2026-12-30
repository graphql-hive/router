<!--
Sections 5.2 to 5.5 of `docs/cache-control.spec.md` in graphql-hive/federation-composition-rs,
copied for the `the_specs_examples` test in `lifetimes.rs`. Keep the two the same.
-->

### 5.2 Root fields and lists

In a root fetch, the root field decides how long a list or object lives, and what's selected under it can only lower that. The size and order of a list are data too: if `{ users { name } }` took `name`'s 3600, a new user could be missing from it for an hour.

```graphql
type Query {
  me: User
  users: [User]
  recentUsers: [User] @cacheControl(maxAge: 30)
  topUsers: [User] @cacheControl(maxAge: 600)
  teams: [Team]
  userCount: Int
  signups: Int @cacheControl(maxAge: 20)
}

type User @key(fields: "id") @cacheControl(maxAge: 60) {
  id: ID!
  name: String @cacheControl(maxAge: 3600)
  bio: String
  status: String @cacheControl(maxAge: 5)
  email: String @cacheControl(scope: PRIVATE)
  bestFriend: User
  friends: [User] @cacheControl(maxAge: 10)
  address: Address @cacheControl(inheritMaxAge: true)
  team: Team
}

type Address {
  city: String
}

type Team {
  name: String
  slogan: String @cacheControl(maxAge: 300)
}
```

The root field has no hint, so its return type's counts:

| Root fetch | Lifetime |
| --- | --- |
| `{ users { __typename } }` | 60: counting them is reading the list |
| `{ users { id } }` | 60 |
| `{ users { bio } }` | 60 |
| `{ users { name } }` | 60: a field can't raise it |
| `{ users { status } }` | 5: a field can lower it |
| `{ users { name status } }` | 5 |
| `{ users { email } }` | 60, private |
| `{ me { name } }` | 60: a single object is the same as a list |
| `{ teams { __typename } }` | 0: neither `teams` nor `Team` has a `maxAge` |
| `{ teams { slogan } }` | 0 |

The root field has its own, which replaces the type's:

| Root fetch | Lifetime |
| --- | --- |
| `{ recentUsers { __typename } }` | 30 |
| `{ recentUsers { name } }` | 30 |
| `{ recentUsers { status } }` | 5 |
| `{ topUsers { __typename } }` | 600 |
| `{ topUsers { bio } }` | 600: `User`'s 60 doesn't count here |
| `{ topUsers { status } }` | 5 |

Objects and lists under it:

| Root fetch | Lifetime |
| --- | --- |
| `{ topUsers { bestFriend { name } } }` | 60: `bestFriend` has no hint, so it's `User`'s |
| `{ topUsers { friends { __typename } } }` | 10 |
| `{ topUsers { friends { status } } }` | 5 |
| `{ topUsers { address { city } } }` | 600: inherited from `topUsers` |
| `{ users { address { city } } }` | 60 |
| `{ topUsers { team { name } } }` | 0: neither `team` nor `Team` has a `maxAge` |
| `{ topUsers { team { slogan } } }` | 0 |

Scalars, several root fields, aliases and fragments:

| Root fetch | Lifetime |
| --- | --- |
| `{ signups }` | 20 |
| `{ userCount }` | 0: a root field without a `maxAge` |
| `{ topUsers { name } signups }` | 20: one fetch is one entry, so the lowest wins |
| `{ topUsers { name } userCount }` | 0 |
| `{ a: topUsers { name } b: topUsers { status } }` | 5 |
| `{ topUsers { ... on User { status } } }` | 5 |
| `{ topUsers { ...F } } fragment F on User { status }` | 5 |

### 5.3 Entities

In an entity fetch there's no list, and the type's `maxAge` is the default for its fields (3.3, step 6). With the schema of 5.2:

| Entity fetch | Lifetime |
| --- | --- |
| `User { name }` | 3600 |
| `User { id name }` | 3600: the key doesn't count |
| `User { __typename id }` | 60: nothing else is left |
| `User { bio }` | 60: a new field without a hint gets the default |
| `User { name bio }` | 60: they share one entry, so the lowest wins |
| `User { status }` | 5 |
| `User { name status }` | 5 |
| `User { name email }` | 60, private: `email` has a hint, but no `maxAge` |
| `User { name bestFriend { name } }` | 60 |
| `User { name friends { __typename } }` | 10 |
| `User { name address { city } }` | 60: inherited from `User` |
| `User { name team { slogan } }` | 0 |

Types without a `maxAge`, and with several keys:

```graphql
type Query {
  brand: Brand
}

type Brand @key(fields: "id") {
  id: ID!
  name: String @cacheControl(maxAge: 300)
  country: String
}

type Product @key(fields: "id") @key(fields: "upc") @cacheControl(maxAge: 60) {
  id: ID!
  upc: String!
  name: String @cacheControl(maxAge: 3600)
}
```

| Fetch | Lifetime |
| --- | --- |
| `{ brand { name } }` | 0: `brand` has no lifetime, whatever `name` says |
| `Brand { id name }` | 300 |
| `Brand { name country }` | 0: `country` has no default to take |
| `Brand { id }` | 0 |
| `Product { name }` | 3600 |
| `Product { id name }` | 60: the lookup may have been by `upc`, so `id` can be out of date |

### 5.4 Interfaces

```graphql
type Query {
  media: [Media]
  latest: [Media] @cacheControl(maxAge: 30)
  archive: [Media] @cacheControl(maxAge: 600)
  shelf: Shelf
}

type Shelf @cacheControl(maxAge: 600) {
  items: [Media]
}

interface Media {
  id: ID!
  title: String
  creator: Person
}

type Book implements Media @key(fields: "id") @cacheControl(maxAge: 300) {
  id: ID!
  title: String @cacheControl(maxAge: 3600)
  creator: Person
  pages: Int
}

type Movie implements Media @key(fields: "id") @cacheControl(maxAge: 60) {
  id: ID!
  title: String @cacheControl(maxAge: 10)
  creator: Person @cacheControl(maxAge: 40)
  runtime: Int @cacheControl(maxAge: 20)
}

type Person @key(fields: "id") @cacheControl(maxAge: 900) {
  id: ID!
  name: String
}
```

The root field has no hint, and neither does `Media`, so it's the lowest of `Book` and `Movie`:

| Root fetch | Lifetime |
| --- | --- |
| `{ media { __typename } }` | 60 |
| `{ media { id } }` | 60 |
| `{ media { title } }` | 10: the object can be a `Movie`, so `Movie.title` counts |
| `{ media { creator { name } } }` | 40: `Movie.creator` counts too |
| `{ media { ... on Book { title } } }` | 60: only `Book.title` counts, but movies are still in the list |
| `{ media { ... on Movie { title } } }` | 10 |
| `{ media { ... on Book { pages } ... on Movie { runtime } } }` | 20 |
| `{ media { title ... on Book { pages } } }` | 10 |
| `{ shelf { __typename } }` | 600 |
| `{ shelf { items { __typename } } }` | 60 |
| `{ shelf { items { title } } }` | 10 |

The root field has its own, which replaces that:

| Root fetch | Lifetime |
| --- | --- |
| `{ latest { __typename } }` | 30 |
| `{ latest { title } }` | 10 |
| `{ archive { __typename } }` | 600 |
| `{ archive { title } }` | 10 |
| `{ archive { ... on Book { title } } }` | 600 |
| `{ archive { ... on Movie { id } } }` | 600: `Movie`'s 60 doesn't count here |
| `{ archive { ... on Movie { runtime } } }` | 20 |
| `{ archive { ... on Book { creator { name } } } }` | 600: `Person`'s 900 can't raise it |
| `{ archive { ...F } } fragment F on Media { title }` | 10 |
| `{ archive { ... on Book { ...F } } } fragment F on Media { title }` | 600: inside `... on Book` it's only a `Book` |

Entity fetches go by the entity's own type, even when it's selected through the interface:

| Entity fetch | Lifetime |
| --- | --- |
| `Book { title }` | 3600 |
| `Media { title }` of a `Book` | 3600 |
| `Book { title pages }` | 300 |
| `Book { title creator { name } }` | 300 |
| `Movie { title }` | 10 |
| `Media { title }` of a `Movie` | 10 |
| `Media { id }` of a `Movie` | 60 |
| `Movie { runtime }` | 20 |

#### An interface with its own `maxAge`

It replaces the lowest of its types, and isn't passed down to them.

```graphql
type Query {
  media: [Media]
  latest: [Media] @cacheControl(maxAge: 30)
}

interface Media @cacheControl(maxAge: 120) {
  id: ID!
  title: String
}

type Book implements Media @key(fields: "id") @cacheControl(maxAge: 300) {
  id: ID!
  title: String
}

type Movie implements Media @key(fields: "id") @cacheControl(maxAge: 60) {
  id: ID!
  title: String @cacheControl(maxAge: 10)
}
```

| Fetch | Lifetime |
| --- | --- |
| `{ media { __typename } }` | 120, even though `Movie` says 60 |
| `{ media { ... on Movie { id } } }` | 120 |
| `{ media { title } }` | 10 |
| `{ latest { __typename } }` | 30 |
| `Media { id }` of a `Movie` | 60 |
| `Book { title }` | 300 |

#### A type without a `maxAge`

```graphql
type Query {
  media: [Media]
  latest: [Media] @cacheControl(maxAge: 30)
}

interface Media {
  id: ID!
  title: String
}

type Book implements Media @key(fields: "id") @cacheControl(maxAge: 300) {
  id: ID!
  title: String
}

type Movie implements Media @key(fields: "id") {
  id: ID!
  title: String
}
```

| Fetch | Lifetime |
| --- | --- |
| `{ media { __typename } }` | 0: `Movie` has none, so `Media` has none |
| `{ media { ... on Book { title } } }` | 0 |
| `{ latest { title } }` | 30: `latest` says how long |
| `Book { title }` | 300 |
| `Movie { title }` | 0 |

#### A type with `inheritMaxAge`

```graphql
type Query {
  media: [Media]
  latest: [Media] @cacheControl(maxAge: 30)
}

interface Media {
  id: ID!
  title: String
}

type Book implements Media @key(fields: "id") @cacheControl(maxAge: 300) {
  id: ID!
  title: String
}

type Movie implements Media @key(fields: "id") @cacheControl(inheritMaxAge: true) {
  id: ID!
  title: String
}
```

| Fetch | Lifetime |
| --- | --- |
| `{ media { title } }` | 300: `Movie` adds no limit |
| `{ latest { title } }` | 30 |
| `Movie { title }` | 0: an entity has nothing above it to inherit from |

#### Private types and fields

```graphql
type Query {
  media: [Media]
  latest: [Media] @cacheControl(maxAge: 30, scope: PUBLIC)
  books: [Book]
}

interface Media {
  id: ID!
  title: String
}

type Book implements Media @key(fields: "id") @cacheControl(maxAge: 300) {
  id: ID!
  title: String
  notes: String @cacheControl(scope: PRIVATE)
}

type Movie implements Media @key(fields: "id") @cacheControl(maxAge: 60, scope: PRIVATE) {
  id: ID!
  title: String
}
```

| Fetch | Lifetime |
| --- | --- |
| `{ media { __typename } }` | 60, private: it can hold a `Movie` |
| `{ media { ... on Book { title } } }` | 60, private |
| `{ latest { title } }` | 30, private: `PUBLIC` doesn't undo `PRIVATE` |
| `{ books { title } }` | 300 |
| `{ books { notes } }` | 300, private: only when `notes` is selected |
| `Media { title }` of a `Book` | 300 |
| `Book { notes }` | 300, private |
| `Movie { title }` | 60, private |

### 5.5 Unions

A union works like an interface without a hint. It has no fields, so everything but `__typename` is selected through a fragment.

```graphql
type Query {
  search: [SearchResult]
  suggestions: [SearchResult] @cacheControl(maxAge: 30)
  bestMatch: SearchResult @cacheControl(maxAge: 600)
}

union SearchResult = Book | Movie

interface Titled {
  title: String
}

type Book implements Titled @key(fields: "id") @cacheControl(maxAge: 300) {
  id: ID!
  title: String @cacheControl(maxAge: 3600)
  pages: Int
}

type Movie implements Titled @key(fields: "id") @cacheControl(maxAge: 60) {
  id: ID!
  title: String @cacheControl(maxAge: 10)
}
```

| Fetch | Lifetime |
| --- | --- |
| `{ search { __typename } }` | 60, the lowest of the members |
| `{ search { ... on Book { title } } }` | 60: movies are in the list too, as empty objects |
| `{ search { ... on Movie { title } } }` | 10 |
| `{ search { ... on Book { title } ... on Movie { id } } }` | 60 |
| `{ search { ... on Titled { title } } }` | 10: it can be either |
| `{ suggestions { __typename } }` | 30 |
| `{ suggestions { ... on Movie { title } } }` | 10 |
| `{ bestMatch { __typename } }` | 600 |
| `{ bestMatch { ... on Book { title pages } } }` | 600 |
| `{ bestMatch { ... on Movie { title } } }` | 10 |
| `Book { title }` | 3600 |
| `Movie { title }` | 10 |

#### A member without a `maxAge`, and a private one

```graphql
type Query {
  search: [SearchResult]
  suggestions: [SearchResult] @cacheControl(maxAge: 30)
}

union SearchResult = Book | Movie | Note

type Book @key(fields: "id") @cacheControl(maxAge: 300) {
  id: ID!
}

type Movie @key(fields: "id") {
  id: ID!
}

type Note @key(fields: "id") @cacheControl(maxAge: 60, scope: PRIVATE) {
  id: ID!
}
```

| Fetch | Lifetime |
| --- | --- |
| `{ search { ... on Book { id } } }` | 0, private: `Movie` has no `maxAge`, and it can hold a `Note` |
| `{ suggestions { ... on Book { id } } }` | 30, private |
| `Book { id }` | 300 |
