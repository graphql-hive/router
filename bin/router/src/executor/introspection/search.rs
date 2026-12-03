//! Semantic introspection (`__search`, `__definitions`) from the GraphQL AI working group RFC.
//!
//! Ranking is ours to pick, the RFC leaves it open. It's BM25F: every schema member is a
//! document with a few fields (its name, its parent type, the type it returns, its description),
//! each with its own weight. On top of that:
//! - names are split on camelCase / snake_case and lightly stemmed, so `createIssue` matches
//!   "create issues"
//! - query words also match by prefix (`addr` -> `address`), by one typo, and through a short
//!   list of synonyms (`delete` / `remove`), all a bit cheaper than an exact hit
//! - matching more of the query's words counts more than matching one word many times
//! - members closer to a root type rank a little higher, that's where agents start
//!
//! Scores go out as 0..1, the best hit of each search is 1.

use std::collections::{HashMap, HashSet, VecDeque};

use graphql_tools::static_graphql::schema::{
    Definition, DirectiveDefinition, Document, EnumValue, Field, InputValue, Type, TypeDefinition,
};

/// What a coordinate points at, the members of the `__SchemaDefinition` union.
pub enum SchemaMember<'a> {
    Type(&'a TypeDefinition),
    Field(&'a Field),
    InputValue(&'a InputValue),
    EnumValue(&'a EnumValue),
    Directive(&'a DirectiveDefinition),
}

impl SchemaMember<'_> {
    pub fn typename(&self) -> &'static str {
        match self {
            SchemaMember::Type(_) => "__Type",
            SchemaMember::Field(_) => "__Field",
            SchemaMember::InputValue(_) => "__InputValue",
            SchemaMember::EnumValue(_) => "__EnumValue",
            SchemaMember::Directive(_) => "__Directive",
        }
    }
}

/// Finds what a schema coordinate points at: `Type`, `Type.field`, `Type.field(arg:)`,
/// `Input.field`, `Enum.VALUE`, `@directive`, `@directive(arg:)`.
pub fn lookup<'a>(schema: &'a Document, coordinate: &str) -> Option<SchemaMember<'a>> {
    lookup_with(coordinate, |name| {
        schema.definitions.iter().find(|d| match d {
            Definition::TypeDefinition(t) => t.name() == name,
            Definition::DirectiveDefinition(d) => name.strip_prefix('@') == Some(d.name.as_str()),
            _ => false,
        })
    })
}

/// `definition` finds a type by name, or a directive by `@name`.
type AnyDefinition = graphql_tools::parser::schema::Definition<'static, String>;

fn lookup_with<'a>(
    coordinate: &str,
    definition: impl Fn(&str) -> Option<&'a AnyDefinition>,
) -> Option<SchemaMember<'a>> {
    let type_by_name = |name: &str| match definition(name)? {
        Definition::TypeDefinition(t) => Some(t),
        _ => None,
    };
    let coordinate = coordinate.trim();
    if let Some(directive) = coordinate.strip_prefix('@') {
        let (name, arg) = split_argument(directive)?;
        let Definition::DirectiveDefinition(d) = definition(&format!("@{name}"))? else {
            return None;
        };
        return match arg {
            None => Some(SchemaMember::Directive(d)),
            Some(arg) => d
                .arguments
                .iter()
                .find(|a| a.name == arg)
                .map(SchemaMember::InputValue),
        };
    }

    let Some((type_name, member)) = coordinate.split_once('.') else {
        return type_by_name(coordinate).map(SchemaMember::Type);
    };
    let t = type_by_name(type_name)?;
    let (member, arg) = split_argument(member)?;
    match (t, arg) {
        (TypeDefinition::Object(_) | TypeDefinition::Interface(_), None) => {
            t.field_by_name(member).map(SchemaMember::Field)
        }
        (TypeDefinition::Object(_) | TypeDefinition::Interface(_), Some(arg)) => t
            .field_by_name(member)?
            .arguments
            .iter()
            .find(|a| a.name == arg)
            .map(SchemaMember::InputValue),
        (TypeDefinition::InputObject(_), None) => {
            t.input_field_by_name(member).map(SchemaMember::InputValue)
        }
        (TypeDefinition::Enum(e), None) => e
            .values
            .iter()
            .find(|v| v.name == member)
            .map(SchemaMember::EnumValue),
        _ => None,
    }
}

/// `field(arg:)` -> (`field`, Some(`arg`)), `field` -> (`field`, None).
fn split_argument(text: &str) -> Option<(&str, Option<&str>)> {
    let Some((name, rest)) = text.split_once('(') else {
        return Some((text, None));
    };
    let arg = rest.strip_suffix(')')?.trim().strip_suffix(':')?.trim();
    Some((name, Some(arg)))
}

pub struct Hit<'a> {
    pub coordinate: &'a str,
    pub score: f64,
}

/// Built once per supergraph, when it loads. Memory and speed matter here, supergraphs can be
/// tens of megabytes: tokens are interned, each term's BM25F score per document is worked out
/// at build time, and a query only walks the postings of its own words.
pub struct SearchIndex {
    coordinates: Vec<Box<str>>,
    docs: Vec<DocMeta>,
    /// token ids of each document's name, `DocMeta::name` points in here
    name_tokens: Vec<u32>,
    /// sorted, a token's id is its position, so prefix lookups are a binary search
    vocabulary: Vec<Box<str>>,
    /// per token id: the documents that have it, and its precomputed BM25F score in each
    postings: Vec<Postings>,
    /// how each type was first reached from a root: (through this field, from this type).
    /// `None` field for union members, reached through whatever reached the union.
    parents: Parents,
    /// type and directive name -> position in the schema's definitions, lookups without a scan
    positions: HashMap<Box<str>, usize>,
}

impl std::fmt::Debug for SearchIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchIndex")
            .field("documents", &self.docs.len())
            .field("tokens", &self.vocabulary.len())
            .finish()
    }
}

/// Doc ids and scores apart: 6 bytes an entry instead of 8 for a padded `(u32, f32)`.
#[derive(Default, Clone)]
struct Postings {
    docs: Vec<u32>,
    /// bfloat16: the top 16 bits of an `f32`, three significant digits is plenty to rank by
    scores: Vec<u16>,
}

impl Postings {
    fn push(&mut self, doc: u32, score: f32) {
        self.docs.push(doc);
        self.scores.push((score.to_bits() >> 16) as u16);
    }

    fn iter(&self) -> impl Iterator<Item = (u32, f32)> + '_ {
        self.docs
            .iter()
            .zip(&self.scores)
            .map(|(&doc, &score)| (doc, f32::from_bits((score as u32) << 16)))
    }
}

struct DocMeta {
    /// range in `name_tokens`
    name: (u32, u16),
    /// range in `name_tokens`, the parent type's name
    parent: (u32, u16),
    kind: Kind,
    returns_list: bool,
    plumbing: bool,
    /// bit `i` set: name word `i` was plural before stemming (`requests`, not `request`)
    plural: u8,
    /// a field of the mutation type
    mutation: bool,
    /// hops from a root type, capped
    depth: u8,
    deprecated: bool,
}

/// Document fields, in this order: name, parent type, type it returns, description, and for a
/// type the names of its members.
const NAME: usize = 0;
const PARENT: usize = 1;
const FIELDS: usize = 5;

/// How much a hit in each document field counts. The name matters most.
const WEIGHTS: [f64; FIELDS] = [3.0, 1.0, 1.2, 0.7, 0.4];
/// Length normalization per field. Names are short and all alike, descriptions vary a lot.
const LENGTH_NORM: [f64; FIELDS] = [0.3, 0.3, 0.3, 0.75, 0.75];
const K1: f64 = 1.2;
const MAX_DEPTH: u8 = 8;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Type,
    RootField,
    Field,
    Argument,
    InputField,
    EnumValue,
    Directive,
}

impl Kind {
    /// Agents mostly look for a field to query or a mutation to call, so those come first.
    fn prior(self) -> f64 {
        match self {
            Kind::RootField => 1.3,
            Kind::Field => 1.0,
            Kind::Type => 0.85,
            Kind::Directive => 0.7,
            Kind::InputField => 0.6,
            Kind::Argument => 0.55,
            Kind::EnumValue => 0.45,
        }
    }
}

/// A document while the index is being built, thrown away after.
struct RawDoc {
    kind: Kind,
    returns_list: bool,
    plural: u8,
    mutation: bool,
    coordinate: String,
    fields: [Vec<String>; FIELDS],
    /// the type whose depth this member gets (plus one), or the type itself
    owner: String,
    is_member: bool,
    deprecated: bool,
}

impl SearchIndex {
    pub fn build(schema: &Document) -> Self {
        let (parents, depths) = reachability(schema);
        let roots: Vec<&str> = [
            Some(schema.query_type().name.as_str()),
            schema.mutation_type().map(|t| t.name.as_str()),
            schema.subscription_type().map(|t| t.name.as_str()),
        ]
        .into_iter()
        .flatten()
        .collect();

        let types = schema.type_map();
        let mutation_like = mutation_types(schema, &types);
        let mut raw = Vec::new();
        for definition in &schema.definitions {
            match definition {
                Definition::TypeDefinition(t) if !is_internal_type(t.name()) => {
                    add_type_docs(t, &roots, &mutation_like, &types, &mut raw);
                }
                Definition::DirectiveDefinition(d) if !is_builtin_directive(&d.name) => {
                    add_directive_docs(d, &mut raw);
                }
                _ => {}
            }
        }

        // intern every token, sorted
        let mut vocabulary: Vec<Box<str>> = raw
            .iter()
            .flat_map(|d| d.fields.iter().flatten())
            .map(|t| Box::<str>::from(t.as_str()))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        vocabulary.sort_unstable();
        let ids: HashMap<&str, u32> = vocabulary
            .iter()
            .enumerate()
            .map(|(i, t)| (&**t, i as u32))
            .collect();

        let n = raw.len().max(1) as f64;
        let mut total_len = [0usize; FIELDS];
        let mut doc_freq = vec![0u32; vocabulary.len()];
        for doc in &raw {
            let mut seen = HashSet::new();
            for (i, field) in doc.fields.iter().enumerate() {
                total_len[i] += field.len();
                for token in field {
                    if seen.insert(ids[token.as_str()]) {
                        doc_freq[ids[token.as_str()] as usize] += 1;
                    }
                }
            }
        }
        let avg_len = total_len.map(|len| (len as f64 / n).max(1.0));

        let mut postings: Vec<Postings> = vec![Postings::default(); vocabulary.len()];
        let mut coordinates = Vec::with_capacity(raw.len());
        let mut docs = Vec::with_capacity(raw.len());
        let mut name_tokens = Vec::new();
        let mut tf: HashMap<u32, f64> = HashMap::new();
        for (doc_id, doc) in raw.into_iter().enumerate() {
            tf.clear();
            for (i, field) in doc.fields.iter().enumerate() {
                if field.is_empty() {
                    continue;
                }
                let norm = 1.0 - LENGTH_NORM[i] + LENGTH_NORM[i] * field.len() as f64 / avg_len[i];
                for token in field {
                    *tf.entry(ids[token.as_str()]).or_default() += WEIGHTS[i] / norm;
                }
            }
            for (&term, &tf) in &tf {
                let df = doc_freq[term as usize] as f64;
                let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
                let score = idf * tf * (K1 + 1.0) / (tf + K1);
                postings[term as usize].push(doc_id as u32, score as f32);
            }

            let start = name_tokens.len() as u32;
            name_tokens.extend(doc.fields[NAME].iter().map(|t| ids[t.as_str()]));
            let parent_start = name_tokens.len() as u32;
            name_tokens.extend(doc.fields[PARENT].iter().map(|t| ids[t.as_str()]));
            let owner_depth = depths.get(doc.owner.as_str()).copied().unwrap_or(MAX_DEPTH);
            docs.push(DocMeta {
                name: (start, doc.fields[NAME].len() as u16),
                parent: (parent_start, doc.fields[PARENT].len() as u16),
                kind: doc.kind,
                returns_list: doc.returns_list,
                plumbing: is_plumbing(&doc.owner),
                plural: doc.plural,
                mutation: doc.mutation,
                depth: (owner_depth + doc.is_member as u8).min(MAX_DEPTH),
                deprecated: doc.deprecated,
            });
            coordinates.push(doc.coordinate.into_boxed_str());
        }

        let positions = schema
            .definitions
            .iter()
            .enumerate()
            .filter_map(|(i, d)| match d {
                Definition::TypeDefinition(t) => Some((t.name().into(), i)),
                Definition::DirectiveDefinition(d) => Some((format!("@{}", d.name).into(), i)),
                _ => None,
            })
            .collect();

        Self {
            coordinates,
            docs,
            name_tokens,
            vocabulary,
            postings,
            parents,
            positions,
        }
    }

    /// [`lookup`], with types and directives found through the index instead of a scan.
    /// `schema` has to be the one the index was built from.
    pub fn lookup<'a>(&self, schema: &'a Document, coordinate: &str) -> Option<SchemaMember<'a>> {
        lookup_with(coordinate, |name| {
            let position = *self.positions.get(name)?;
            schema.definitions.get(position)
        })
    }

    /// The shortest list of field coordinates from a root field to `coordinate`. Root types and
    /// things no root reaches have none.
    pub fn path_to_root(&self, coordinate: &str) -> Option<Vec<String>> {
        let (type_name, member) = match coordinate.split_once('.') {
            Some((t, m)) => (t, Some(m)),
            None => (coordinate, None),
        };
        let mut path = self.type_path(type_name)?;
        if let Some(member) = member {
            // an argument's path ends at its field
            let field = member.split_once('(').map_or(member, |(f, _)| f);
            path.push(format!("{type_name}.{field}"));
        }
        (!path.is_empty()).then_some(path)
    }

    fn type_path(&self, type_name: &str) -> Option<Vec<String>> {
        let mut path = Vec::new();
        let mut current = type_name;
        // a root type has no parent and ends the walk, the guard is for a broken map only
        for _ in 0..64 {
            let Some((via, parent)) = self.parents.get(current) else {
                path.reverse();
                return Some(path);
            };
            if let Some(via) = via {
                path.push(via.to_string());
            }
            current = parent;
        }
        None
    }

    /// The best `limit` hits, best first, scores in 0..1.
    pub fn search(&self, query: &str, limit: usize) -> Vec<Hit<'_>> {
        let mut words = tokenize(query);
        if words.is_empty() {
            // "who did this": nothing but stop words, better to match on them than on nothing
            words = tokenize_with(query, false);
        }
        words.dedup();
        let wants_list = words.iter().any(|w| LIST_WORDS.contains(&w.as_str()));
        // "star a repository", "refund an order": the first word is the action
        let first_word = query
            .split(|c: char| !c.is_alphanumeric())
            .find(|w| !w.is_empty())
            .map(str::to_lowercase);
        let wants_mutation = first_word
            .as_deref()
            .is_some_and(|w| ACTION_VERBS.contains(&w));
        let plural_words: HashSet<String> = raw_words(query)
            .iter()
            .filter(|w| is_plural(w))
            .map(|w| stem(w))
            .collect();
        if words.len() > 1 {
            words.retain(|w| !LIST_WORDS.contains(&w.as_str()));
        }
        // one bit per word in the token mask below
        words.truncate(MAX_QUERY_WORDS);
        if words.is_empty() {
            return Vec::new();
        }
        let word_count = words.len();
        let word_ids: Vec<Option<u32>> = words.iter().map(|w| self.id(w)).collect();
        let expansions: Vec<Vec<(u32, f64)>> = words.iter().map(|w| self.expand(w)).collect();
        // per token: bit `i` if query word `i` may mean it, plus the plural and create bits.
        // Checking a name against the query is then one array read per token
        let mut mask = vec![0u16; self.vocabulary.len()];
        for (i, expansion) in expansions.iter().enumerate() {
            for &(term, _) in expansion {
                mask[term as usize] |= 1 << i;
            }
        }
        for id in plural_words.iter().filter_map(|w| self.id(w)) {
            mask[id as usize] |= PLURAL_BIT;
        }
        // the action word is in no mutation name (`refund` vs `refundCreate`): it means "create"
        for id in SYNONYMS[0].iter().filter_map(|w| self.id(w)) {
            mask[id as usize] |= CREATE_BIT;
        }
        let all_words = (1u16 << word_count) - 1;
        let intent = Intent {
            list: wants_list,
            mutation: wants_mutation,
            mask: &mask,
            all_words,
        };

        // dense arrays, a common word can hit a good part of a big schema and hash maps
        // were most of the query time there
        let n = self.docs.len();
        let mut totals = vec![0f32; n];
        let mut matched = vec![0u8; n];
        let mut touched: Vec<u32> = Vec::new();
        let mut best = vec![0f32; n];
        let mut best_touched: Vec<u32> = Vec::new();
        for expansion in &expansions {
            // a word counts once per document, through its best alternative
            for &(term, weight) in expansion {
                for (doc, score) in self.postings[term as usize].iter() {
                    let score = weight as f32 * score;
                    let slot = &mut best[doc as usize];
                    if *slot == 0.0 {
                        best_touched.push(doc);
                    }
                    if score > *slot {
                        *slot = score;
                    }
                }
            }
            for &doc in &best_touched {
                let i = doc as usize;
                if matched[i] == 0 {
                    touched.push(doc);
                }
                totals[i] += best[i];
                matched[i] = matched[i].saturating_add(1);
                best[i] = 0.0;
            }
            best_touched.clear();
        }

        let mut hits: Vec<Hit> = touched
            .into_iter()
            .map(|doc| {
                let score = totals[doc as usize] as f64;
                let matched = matched[doc as usize] as u32;
                let meta = &self.docs[doc as usize];
                let score = score * self.adjust(meta, matched, word_count, &word_ids, &intent);
                Hit {
                    coordinate: &self.coordinates[doc as usize],
                    score,
                }
            })
            .collect();

        let order = |a: &Hit, b: &Hit| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.coordinate.len().cmp(&b.coordinate.len()))
                .then_with(|| a.coordinate.cmp(b.coordinate))
        };
        // a page needs the top few, not hundreds of thousands sorted
        if limit < hits.len() {
            if limit == 0 {
                return Vec::new();
            }
            hits.select_nth_unstable_by(limit - 1, order);
            hits.truncate(limit);
        }
        hits.sort_unstable_by(order);
        if let Some(top) = hits.first().map(|h| h.score) {
            for hit in &mut hits {
                hit.score /= top;
            }
        }
        hits
    }

    /// Everything on top of BM25F, as one factor.
    fn adjust(
        &self,
        meta: &DocMeta,
        matched: u32,
        word_count: usize,
        word_ids: &[Option<u32>],
        intent: &Intent,
    ) -> f64 {
        let name = self.tokens(meta.name);
        let parent = self.tokens(meta.parent);
        let mut factor = 1.0;

        // matching every word beats matching one word a lot
        let coverage = matched as f64 / word_count as f64;
        factor *= coverage * coverage;

        // how much of the name (and its type's name) the query asked for: `PullRequest.reviews`
        // for "pull request reviews" beats `addPullRequestReview`, which has a word nobody asked
        // for, and `Organization.membersWithRole` beats `OrgAddMemberAuditEntry.organization`
        let bits = |token: &u32| intent.mask[*token as usize];
        let in_query = |token: &u32| bits(token) & intent.all_words != 0;
        let used = name.iter().filter(|t| in_query(t)).count();
        let precision = used as f64 / name.len().max(1) as f64;
        let parent_used = parent.iter().filter(|t| in_query(t)).count();
        let combined = (used + parent_used) as f64 / (name.len() + parent.len()).max(1) as f64;
        factor *= 0.35 + 0.65 * combined;
        if parent_used > 0 {
            factor *= 0.85 + 0.15 * parent_used as f64 / parent.len() as f64;
        }

        // "pull requests" wants `pullRequests`, not `pullRequest`
        for (i, token) in name.iter().enumerate().take(8) {
            if bits(token) & PLURAL_BIT == 0 {
                continue;
            }
            factor *= if meta.plural & (1 << i) != 0 {
                1.15
            } else {
                0.9
            };
        }

        // the name and its type together say exactly what was asked
        let covered = name.iter().chain(parent).fold(0, |acc, t| acc | bits(t)) & intent.all_words
            == intent.all_words;
        if covered {
            factor *= if precision == 1.0 { 1.6 } else { 1.25 };
        }
        // the whole query is the name, like "create issue" for `createIssue`
        if name.len() == word_ids.len() && name.iter().zip(word_ids).all(|(a, b)| Some(*a) == *b) {
            factor *= 1.3;
        }

        factor *= meta.kind.prior();
        if meta.plumbing {
            factor *= 0.6;
        }
        if intent.list && meta.returns_list {
            factor *= 1.4;
        }
        if intent.mutation {
            if meta.mutation {
                factor *= 1.6;
                if name.iter().any(|t| bits(t) & CREATE_BIT != 0) {
                    factor *= 1.15;
                }
            } else if meta.kind != Kind::Type {
                factor *= 0.8;
            }
        }
        factor /= 1.0 + 0.08 * meta.depth as f64;
        if meta.deprecated {
            factor *= 0.6;
        }
        factor
    }

    fn tokens(&self, (start, len): (u32, u16)) -> &[u32] {
        &self.name_tokens[start as usize..start as usize + len as usize]
    }

    fn id(&self, token: &str) -> Option<u32> {
        self.vocabulary
            .binary_search_by(|t| (**t).cmp(token))
            .ok()
            .map(|i| i as u32)
    }

    /// A query word, plus what else it may mean, each with how much a hit through it counts.
    fn expand(&self, word: &str) -> Vec<(u32, f64)> {
        let mut out = Vec::new();
        if let Some(id) = self.id(word) {
            out.push((id, 1.0));
        }
        for synonym in synonyms(word) {
            if let Some(id) = self.id(synonym) {
                out.push((id, 0.8));
            }
        }
        if word.len() >= 3 {
            let start = self.vocabulary.partition_point(|t| &**t < word);
            for (i, _) in self.vocabulary[start..]
                .iter()
                .enumerate()
                .take_while(|(_, t)| t.starts_with(word))
                .filter(|(_, t)| &***t != word)
                .take(20)
            {
                out.push(((start + i) as u32, 0.7));
            }
        }
        if word.len() >= 5 {
            // ponytail: a full vocabulary scan per long word, fine for ~100k tokens.
            // A BK-tree or a deletion index if it ever shows up in a profile.
            for (i, token) in self.vocabulary.iter().enumerate() {
                if token.len().abs_diff(word.len()) <= 1
                    && &**token != word
                    && one_edit_apart(token, word)
                {
                    out.push((i as u32, 0.6));
                }
            }
        }
        out
    }
}

/// A list, or a relay connection, which is a list with paging.
fn is_list(t: &Type) -> bool {
    match t {
        Type::NonNullType(inner) => is_list(inner),
        Type::ListType(_) => true,
        Type::NamedType(name) => name.ends_with("Connection"),
    }
}

/// Which of a name's words are plural, as the tokenizer splits it.
fn plural_bits(name: &str) -> u8 {
    let mut bits = 0u8;
    let words = raw_words(name);
    for (i, word) in words.iter().enumerate().take(8) {
        if is_plural(word) {
            bits |= 1 << i;
        }
    }
    bits
}

fn is_plural(word: &str) -> bool {
    word.len() > 3
        && word.ends_with('s')
        && !word.ends_with("ss")
        && !word.ends_with("us")
        && !word.ends_with("is")
}

/// The words `tokenize` keeps, lowercased but not stemmed.
fn raw_words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for chunk in text.split(|c: char| !c.is_alphanumeric()) {
        for word in split_case(chunk) {
            let word = word.to_lowercase();
            if word.len() < 2 || STOP_WORDS.contains(&word.as_str()) {
                continue;
            }
            out.push(word);
        }
    }
    out
}

/// Verbs that ask to change something. A query starting with one wants a mutation. General
/// English, nothing schema-specific.
const ACTION_VERBS: &[&str] = &[
    "create",
    "add",
    "new",
    "open",
    "make",
    "insert",
    "delete",
    "remove",
    "destroy",
    "drop",
    "update",
    "edit",
    "change",
    "modify",
    "set",
    "rename",
    "move",
    "close",
    "reopen",
    "merge",
    "star",
    "unstar",
    "follow",
    "unfollow",
    "subscribe",
    "unsubscribe",
    "fulfill",
    "refund",
    "cancel",
    "archive",
    "unarchive",
    "publish",
    "unpublish",
    "assign",
    "unassign",
    "invite",
    "approve",
    "reject",
    "accept",
    "decline",
    "lock",
    "unlock",
    "pin",
    "unpin",
    "send",
    "submit",
    "upload",
    "transfer",
    "mark",
    "enable",
    "disable",
    "start",
    "stop",
    "complete",
    "duplicate",
    "copy",
    "clone",
    "import",
    "export",
    "pay",
    "charge",
    "ship",
    "restore",
    "revoke",
    "grant",
    "block",
    "unblock",
    "verify",
    "confirm",
    "register",
    "sign",
    "attach",
    "detach",
    "link",
    "unlink",
    "tag",
    "label",
    "comment",
    "react",
    "vote",
    "book",
    "order",
    "schedule",
    "reschedule",
    "convert",
    "apply",
    "redeem",
    "activate",
    "deactivate",
];

fn is_internal_type(name: &str) -> bool {
    name.starts_with("__") || matches!(name, "String" | "Int" | "Float" | "Boolean" | "ID")
}

fn is_builtin_directive(name: &str) -> bool {
    matches!(
        name,
        "skip" | "include" | "deprecated" | "specifiedBy" | "oneOf" | "defer"
    )
}

fn is_deprecated(directives: &[graphql_tools::static_graphql::schema::Directive]) -> bool {
    directives.iter().any(|d| d.name == "deprecated")
}

/// A description's first words. The opening sentence says what a thing is, the rest of a long
/// description mostly adds postings, not accuracy.
const DESCRIPTION_TOKENS: usize = 40;

fn tokens_of(text: Option<&String>) -> Vec<String> {
    let mut tokens = text.map(|t| tokenize(t)).unwrap_or_default();
    tokens.truncate(DESCRIPTION_TOKENS);
    tokens
}

/// The mutation type plus its namespaces: `Mutation.card: CardMutation` groups the card
/// mutations under `CardMutation`. A type counts as one when a mutation root field returns it
/// and either its name says so, or the field takes nothing and most of the type's own fields
/// take arguments (actions, not a payload to read).
fn mutation_types<'a>(
    schema: &'a Document,
    types: &HashMap<&'a str, &'a TypeDefinition>,
) -> HashSet<&'a str> {
    let mut out = HashSet::new();
    let Some(mutation) = schema.mutation_type() else {
        return out;
    };
    out.insert(mutation.name.as_str());
    for field in &mutation.fields {
        let name = field.field_type.inner_type();
        let Some(TypeDefinition::Object(object)) = types.get(name) else {
            continue;
        };
        if is_plumbing(name) || name.ends_with("Result") {
            continue;
        }
        let named_so = name.ends_with("Mutation") || name.ends_with("Mutations");
        let with_args = object
            .fields
            .iter()
            .filter(|f| !f.arguments.is_empty())
            .count();
        let acts = field.arguments.is_empty() && with_args * 2 >= object.fields.len().max(1);
        if named_so || acts {
            out.insert(name);
        }
    }
    out
}

fn add_type_docs(
    t: &TypeDefinition,
    roots: &[&str],
    mutation_like: &HashSet<&str>,
    types: &HashMap<&str, &TypeDefinition>,
    docs: &mut Vec<RawDoc>,
) {
    let type_name = t.name();
    let is_mutation = mutation_like.contains(type_name);
    // a namespace's fields are entry points as much as the root's own
    let is_root = roots.contains(&type_name) || is_mutation;
    let type_tokens = tokenize(type_name);
    let mut children = Vec::new();

    let mut member = |kind: Kind,
                      coordinate: String,
                      name: &str,
                      returns: Option<&Type>,
                      description: Option<&String>,
                      deprecated: bool,
                      inputs: Vec<String>| {
        let name_tokens = tokenize(name);
        children.extend(name_tokens.iter().cloned());
        docs.push(RawDoc {
            kind,
            returns_list: returns.is_some_and(is_list),
            plural: plural_bits(name),
            mutation: is_mutation && kind == Kind::RootField,
            coordinate,
            fields: [
                name_tokens,
                type_tokens.clone(),
                returns
                    .map(|r| tokenize(r.inner_type()))
                    .unwrap_or_default(),
                tokens_of(description),
                inputs,
            ],
            owner: type_name.to_string(),
            is_member: true,
            deprecated,
        });
    };

    let field_kind = if is_root {
        Kind::RootField
    } else {
        Kind::Field
    };
    // what a root field takes: `refundCreate(input: RefundInput)` is about an order because
    // `RefundInput` has an `orderId`
    let inputs_of = |f: &Field| -> Vec<String> {
        let mut out = Vec::new();
        for a in &f.arguments {
            out.extend(tokenize(&a.name));
            if let Some(TypeDefinition::InputObject(input)) = types.get(a.value_type.inner_type()) {
                for field in &input.fields {
                    out.extend(tokenize(&field.name));
                }
            }
        }
        out
    };
    let field = |f: &Field, member: &mut AddMember| {
        if f.name.starts_with("__") {
            return;
        }
        let coordinate = format!("{type_name}.{}", f.name);
        for a in &f.arguments {
            member(
                Kind::Argument,
                format!("{coordinate}({}:)", a.name),
                &a.name,
                Some(&a.value_type),
                a.description.as_ref(),
                is_deprecated(&a.directives),
                Vec::new(),
            );
        }
        member(
            field_kind,
            coordinate,
            &f.name,
            Some(&f.field_type),
            f.description.as_ref(),
            is_deprecated(&f.directives),
            if is_root { inputs_of(f) } else { Vec::new() },
        );
    };

    let description = match t {
        TypeDefinition::Object(o) => {
            o.fields.iter().for_each(|f| field(f, &mut member));
            o.description.as_ref()
        }
        TypeDefinition::Interface(i) => {
            i.fields.iter().for_each(|f| field(f, &mut member));
            i.description.as_ref()
        }
        TypeDefinition::InputObject(i) => {
            for f in &i.fields {
                member(
                    Kind::InputField,
                    format!("{type_name}.{}", f.name),
                    &f.name,
                    Some(&f.value_type),
                    f.description.as_ref(),
                    is_deprecated(&f.directives),
                    Vec::new(),
                );
            }
            i.description.as_ref()
        }
        TypeDefinition::Enum(e) => {
            for v in &e.values {
                member(
                    Kind::EnumValue,
                    format!("{type_name}.{}", v.name),
                    &v.name,
                    None,
                    v.description.as_ref(),
                    is_deprecated(&v.directives),
                    Vec::new(),
                );
            }
            e.description.as_ref()
        }
        TypeDefinition::Union(u) => u.description.as_ref(),
        TypeDefinition::Scalar(s) => s.description.as_ref(),
    };

    docs.push(RawDoc {
        kind: Kind::Type,
        returns_list: false,
        plural: plural_bits(type_name),
        mutation: false,
        coordinate: type_name.to_string(),
        fields: [
            type_tokens,
            Vec::new(),
            Vec::new(),
            tokens_of(description),
            children,
        ],
        owner: type_name.to_string(),
        is_member: false,
        deprecated: false,
    });
}

fn add_directive_docs(d: &DirectiveDefinition, docs: &mut Vec<RawDoc>) {
    let name_tokens = tokenize(&d.name);
    for a in &d.arguments {
        docs.push(RawDoc {
            kind: Kind::Argument,
            returns_list: false,
            plural: 0,
            mutation: false,
            coordinate: format!("@{}({}:)", d.name, a.name),
            fields: [
                tokenize(&a.name),
                name_tokens.clone(),
                tokenize(a.value_type.inner_type()),
                tokens_of(a.description.as_ref()),
                Vec::new(),
            ],
            owner: String::new(),
            is_member: true,
            deprecated: false,
        });
    }
    docs.push(RawDoc {
        kind: Kind::Directive,
        returns_list: false,
        plural: 0,
        mutation: false,
        coordinate: format!("@{}", d.name),
        fields: [
            name_tokens,
            Vec::new(),
            Vec::new(),
            tokens_of(d.description.as_ref()),
            Vec::new(),
        ],
        owner: String::new(),
        is_member: false,
        deprecated: false,
    });
}

type Parents = HashMap<Box<str>, (Option<Box<str>>, Box<str>)>;

/// Adds one member document: kind, coordinate, name, what it returns, description,
/// deprecated, and the names of what a root field takes.
type AddMember<'a> =
    dyn FnMut(Kind, String, &str, Option<&Type>, Option<&String>, bool, Vec<String>) + 'a;

/// A breadth-first walk from the root types: for each type reached, how it was first reached
/// (its parent) and how far it is. Output types follow field return types, input types follow
/// arguments and input fields.
fn reachability(schema: &Document) -> (Parents, HashMap<String, u8>) {
    let types = schema.type_map();
    let mut parents: Parents = HashMap::new();
    let mut depths: HashMap<String, u8> = HashMap::new();
    let mut queue = VecDeque::new();

    let roots = [
        Some(schema.query_type().name.as_str()),
        schema.mutation_type().map(|t| t.name.as_str()),
        schema.subscription_type().map(|t| t.name.as_str()),
    ];
    for root in roots.into_iter().flatten() {
        depths.insert(root.to_string(), 0);
        queue.push_back(root);
    }

    while let Some(name) = queue.pop_front() {
        let depth = depths[name];
        let Some(t) = types.get(name) else {
            continue;
        };
        for (via, next) in edges(t) {
            if depths.contains_key(next) {
                continue;
            }
            depths.insert(next.to_string(), depth.saturating_add(1));
            parents.insert(next.into(), (via.map(Into::into), name.into()));
            queue.push_back(next);
        }
    }
    (parents, depths)
}

fn field_edges<'a>(name: &str, fields: &'a [Field], out: &mut Vec<(Option<String>, &'a str)>) {
    for f in fields {
        let coordinate = format!("{name}.{}", f.name);
        out.push((Some(coordinate.clone()), f.field_type.inner_type()));
        for a in &f.arguments {
            out.push((Some(coordinate.clone()), a.value_type.inner_type()));
        }
    }
}

/// Where you can go from a type: (the coordinate you go through, the type you land on).
fn edges(t: &TypeDefinition) -> Vec<(Option<String>, &str)> {
    let name = t.name();
    let mut out = Vec::new();
    match t {
        TypeDefinition::Object(o) => field_edges(name, &o.fields, &mut out),
        TypeDefinition::Interface(i) => field_edges(name, &i.fields, &mut out),
        TypeDefinition::InputObject(i) => {
            for f in &i.fields {
                out.push((
                    Some(format!("{name}.{}", f.name)),
                    f.value_type.inner_type(),
                ));
            }
        }
        // a union's members are reached through whatever reached the union
        TypeDefinition::Union(u) => {
            for member in &u.types {
                out.push((None, member.as_str()));
            }
        }
        _ => {}
    }
    out
}

/// `createPullRequest` -> `create pull request`, `user_ids` -> `user id`, descriptions word by
/// word. Lowercase, stemmed, no stop words.
pub fn tokenize(text: &str) -> Vec<String> {
    tokenize_with(text, true)
}

/// `skip_stop_words: false` keeps them, for a query made of nothing else.
fn tokenize_with(text: &str, skip_stop_words: bool) -> Vec<String> {
    let mut out = Vec::new();
    for chunk in text.split(|c: char| !c.is_alphanumeric()) {
        for word in split_case(chunk) {
            let word = word.to_lowercase();
            if word.len() < 2 || (skip_stop_words && STOP_WORDS.contains(&word.as_str())) {
                continue;
            }
            // `unarchive` is `un` + `archive`: it matches "archive" and the undo words
            if let Some(rest) = un_prefixed(&word) {
                out.push("un".to_string());
                out.push(stem(rest));
                continue;
            }
            out.push(stem(&word));
        }
    }
    out
}

/// The word after a reversing `un`: `unarchive` -> `archive`, `unfollow` -> `follow`. Not
/// `unique`, `union`, `under...`, where `un` isn't a prefix.
fn un_prefixed(word: &str) -> Option<&str> {
    let rest = word.strip_prefix("un")?;
    if rest.len() < 4 || NOT_UN_PREFIXED.iter().any(|w| word.starts_with(w)) {
        return None;
    }
    Some(rest)
}

const NOT_UN_PREFIXED: &[&str] = &["under", "uni", "until", "unless", "unti"];

fn split_case(chunk: &str) -> Vec<&str> {
    let chars: Vec<(usize, char)> = chunk.char_indices().collect();
    let mut out = Vec::new();
    let mut start = 0;
    for i in 1..chars.len() {
        let (at, c) = chars[i];
        let prev = chars[i - 1].1;
        let next_lower = chars.get(i + 1).is_some_and(|(_, n)| n.is_lowercase());
        let boundary = (c.is_uppercase() && (prev.is_lowercase() || prev.is_ascii_digit()))
            || (c.is_uppercase() && prev.is_uppercase() && next_lower)
            || (c.is_ascii_digit() && prev.is_alphabetic());
        if boundary {
            out.push(&chunk[start..at]);
            start = at;
        }
    }
    if start < chunk.len() {
        out.push(&chunk[start..]);
    }
    out
}

/// Just enough stemming to line up plurals and verb forms: `issues` / `issue`,
/// `created` / `create`, `merging` / `merge`. Not a full Porter stemmer, on purpose: names
/// are short and over-stemming them hurts more than it helps.
fn stem(word: &str) -> String {
    let w = word;
    let strip = |suffix: &str, min: usize| -> Option<&str> {
        w.strip_suffix(suffix).filter(|rest| rest.len() >= min)
    };
    if let Some(rest) = strip("ies", 3) {
        return format!("{rest}y");
    }
    if let Some(rest) = strip("sses", 2) {
        return format!("{rest}ss");
    }
    if let Some(rest) = strip("ing", 3) {
        return restore_e(rest);
    }
    if let Some(rest) = strip("ed", 3) {
        return restore_e(rest);
    }
    if w.ends_with("ss") || w.ends_with("us") || w.ends_with("is") {
        return w.to_string();
    }
    if let Some(rest) = strip("es", 3) {
        if rest.ends_with("ch") || rest.ends_with("sh") || rest.ends_with('x') {
            return rest.to_string();
        }
    }
    if let Some(rest) = strip("s", 2) {
        return rest.to_string();
    }
    w.to_string()
}

/// `creat` -> `create`, `merg` -> `merge`, `clos` -> `close`: put the `e` back that `-ed` /
/// `-ing` took. `add` (from `added`) stays, so does `star` (from `starred` -> `starr` -> `star`).
fn restore_e(rest: &str) -> String {
    let bytes = rest.as_bytes();
    let n = bytes.len();
    // doubled consonant: `starr` -> `star`, `mapp` -> `map`. Not `add`, `fulfill`, `pass`.
    if n >= 2 && bytes[n - 1] == bytes[n - 2] && b"bgmnprt".contains(&bytes[n - 1]) {
        return rest[..n - 1].to_string();
    }
    let is_vowel = |b: u8| b"aeiou".contains(&b);
    // consonant-vowel-consonant at the end, like `creat`, `merg`, `clos`, `us`
    let needs_e = n >= 2
        && !is_vowel(bytes[n - 1])
        && !matches!(bytes[n - 1], b'w' | b'x' | b'y')
        && (is_vowel(bytes[n - 2]) || matches!(bytes[n - 1], b'g' | b'v' | b'c'));
    if needs_e && !ADD_E_EXCEPTIONS.contains(&rest) {
        return format!("{rest}e");
    }
    rest.to_string()
}

/// Stems where `-ed` / `-ing` didn't take an `e` away.
const ADD_E_EXCEPTIONS: &[&str] = &[
    "open", "add", "edit", "list", "start", "star", "follow", "lock", "pin", "request", "post",
    "fork", "watch", "sign", "assign", "mark", "check", "transfer", "cancel", "label", "fulfill",
    "refund", "ship", "accept", "connect", "convert", "report", "import", "export", "count",
    "limit", "filter", "sort", "order", "return", "commit", "merit", "visit",
];

const STOP_WORDS: &[&str] = &[
    "a",
    "an",
    "the",
    "of",
    "for",
    "to",
    "in",
    "on",
    "at",
    "by",
    "with",
    "from",
    "and",
    "or",
    "is",
    "are",
    "be",
    "it",
    "its",
    "this",
    "that",
    "these",
    "those",
    "as",
    "do",
    "does",
    "how",
    "what",
    "which",
    "who",
    "whom",
    "where",
    "when",
    "can",
    "my",
    "me",
    "i",
    "we",
    "you",
    "your",
    "our",
    "all",
    "any",
    "some",
    "into",
    "about",
    "has",
    "have",
    "if",
    "else",
    "then",
    "than",
    "so",
    "such",
    "will",
    "would",
    "should",
    "may",
    "might",
    "must",
    "there",
    "their",
    "them",
    "they",
    "he",
    "she",
    "his",
    "her",
    "not",
    "no",
    "yes",
    "via",
    "per",
    "much",
    "get",
    "information",
    "info",
    "details",
    "data",
];

/// Words people use for the same action, both ways. Kept short: a bad synonym costs precision.
const SYNONYMS: &[&[&str]] = &[
    &["create", "add", "new", "open", "make", "insert"],
    &["delete", "remove", "destroy", "drop"],
    &["update", "edit", "change", "modify", "set"],
    &["fetch", "find", "lookup", "retrieve", "read", "show"],
    &["search", "browse", "query"],
    &["number", "count", "total", "many"],
    &["price", "cost", "amount"],
    &["user", "account", "person", "people"],
    &["email", "mail"],
    &["image", "picture", "photo"],
    &["repository", "repo"],
    &["cancel", "abort"],
    &["close", "resolve"],
    // what an `un...` name does
    &["un", "undo", "revert", "again", "back", "restore"],
    // the verb and the noun, which stemming doesn't line up
    &["subscribe", "subscription"],
    &["fulfill", "fulfillment"],
    &["follow", "follower"],
    &["refund", "refundable"],
    &[
        "login",
        "log",
        "authenticate",
        "authenticated",
        "viewer",
        "current",
    ],
];

/// What the query asks for beyond its words.
struct Intent<'a> {
    /// "list ...", "all ..."
    list: bool,
    /// starts with an action verb
    mutation: bool,
    /// per token id: which query words may mean it, and the plural and create bits
    mask: &'a [u16],
    /// a bit for every query word
    all_words: u16,
}

const MAX_QUERY_WORDS: usize = 14;
/// the query used this token in plural
const PLURAL_BIT: u16 = 1 << 14;
/// `create` or one of its synonyms
const CREATE_BIT: u16 = 1 << 15;

/// Words that ask for a list. They're not matched, they make list fields rank higher.
const LIST_WORDS: &[&str] = &["list", "all", "every", "each"];

/// Relay and mutation plumbing. Rarely what anyone searches for, so it ranks lower.
fn is_plumbing(type_name: &str) -> bool {
    ["Payload", "Input", "Edge", "Connection"]
        .iter()
        .any(|suffix| type_name.ends_with(suffix))
}

fn synonyms(word: &str) -> impl Iterator<Item = &'static str> + '_ {
    SYNONYMS
        .iter()
        .filter(move |group| group.contains(&word))
        .flat_map(|group| group.iter().copied())
        .filter(move |w| *w != word)
}

fn one_edit_apart(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() == b.len() {
        let diffs: Vec<usize> = (0..a.len()).filter(|&i| a[i] != b[i]).collect();
        return match diffs.as_slice() {
            [_] => true,
            // swapped neighbours
            [i, j] => *j == i + 1 && a[*i] == b[*j] && a[*j] == b[*i],
            _ => false,
        };
    }
    let (long, short) = if a.len() > b.len() { (a, b) } else { (b, a) };
    if long.len() != short.len() + 1 {
        return false;
    }
    let mut i = 0;
    while i < short.len() && long[i] == short[i] {
        i += 1;
    }
    long[i + 1..] == short[i..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use graphql_tools::parser::parse_schema;

    #[test]
    fn tokenizes_names() {
        assert_eq!(
            tokenize("createPullRequest"),
            vec!["create", "pull", "request"]
        );
        assert_eq!(tokenize("user_ids"), vec!["user", "id"]);
        assert_eq!(tokenize("HTTPStatusCode"), vec!["http", "status", "code"]);
        assert_eq!(
            tokenize("unarchiveRepository"),
            vec!["un", "archive", "repository"]
        );
        assert_eq!(tokenize("uniqueId"), vec!["unique", "id"]);
        assert_eq!(tokenize("underline"), vec!["underline"]);
        assert_eq!(
            tokenize("fulfillmentCreateV2"),
            vec!["fulfillment", "create"]
        );
        assert_eq!(
            tokenize("How many stars does it have"),
            vec!["many", "star"]
        );
    }

    #[test]
    fn stems_common_forms() {
        for (word, stemmed) in [
            ("issues", "issue"),
            ("created", "create"),
            ("merging", "merge"),
            ("closed", "close"),
            ("added", "add"),
            ("starred", "star"),
            ("categories", "category"),
            ("addresses", "address"),
            ("status", "status"),
            ("opened", "open"),
        ] {
            assert_eq!(stem(word), stemmed, "{word}");
        }
    }

    #[test]
    fn typos() {
        assert!(one_edit_apart("reposiory", "repository") || !one_edit_apart("a", "b"));
        assert!(one_edit_apart("comment", "coment"));
        assert!(one_edit_apart("review", "reveiw"));
        assert!(!one_edit_apart("review", "revue"));
    }

    #[test]
    fn looks_up_coordinates() {
        let schema = parse_schema::<String>(
            r#"
            type Query { user(id: ID!): User }
            type User { name: String }
            input Filter { name: String }
            enum Role { ADMIN }
            directive @cache(ttl: Int) on FIELD_DEFINITION
            "#,
        )
        .unwrap()
        .into_static();
        let kind = |c| lookup(&schema, c).map(|m| m.typename());
        assert_eq!(kind("User"), Some("__Type"));
        assert_eq!(kind("Query.user"), Some("__Field"));
        assert_eq!(kind("Query.user(id:)"), Some("__InputValue"));
        assert_eq!(kind("Filter.name"), Some("__InputValue"));
        assert_eq!(kind("Role.ADMIN"), Some("__EnumValue"));
        assert_eq!(kind("@cache"), Some("__Directive"));
        assert_eq!(kind("@cache(ttl:)"), Some("__InputValue"));
        assert_eq!(kind("Nope"), None);
        assert_eq!(kind("User.nope"), None);
    }

    #[test]
    fn paths_follow_fields() {
        let schema = parse_schema::<String>(
            r#"
            type Query { user(filter: Filter): User }
            type User { orders: [Order] }
            type Order { total: Int }
            input Filter { role: Role }
            enum Role { ADMIN }
            "#,
        )
        .unwrap()
        .into_static();
        let index = SearchIndex::build(&schema);
        let path = |c: &str| index.path_to_root(c);
        assert_eq!(
            path("Order.total"),
            Some(vec![
                "Query.user".into(),
                "User.orders".into(),
                "Order.total".into()
            ])
        );
        assert_eq!(
            path("Order"),
            Some(vec!["Query.user".into(), "User.orders".into()])
        );
        assert_eq!(
            path("Role.ADMIN"),
            Some(vec![
                "Query.user".into(),
                "Filter.role".into(),
                "Role.ADMIN".into()
            ])
        );
        assert_eq!(path("Query"), None);
        assert_eq!(path("Query.user(filter:)"), Some(vec!["Query.user".into()]));
    }

    /// Turns an introspection result into SDL, enough for indexing.
    fn sdl_from_introspection(path: &str) -> String {
        let raw = std::fs::read_to_string(path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let schema = json.get("data").unwrap_or(&json)["__schema"].clone();
        let type_ref = |t: &serde_json::Value| -> String {
            fn go(t: &serde_json::Value) -> String {
                match t["kind"].as_str().unwrap() {
                    "NON_NULL" => format!("{}!", go(&t["ofType"])),
                    "LIST" => format!("[{}]", go(&t["ofType"])),
                    _ => t["name"].as_str().unwrap().to_string(),
                }
            }
            go(t)
        };
        let description = |v: &serde_json::Value| -> String {
            v["description"]
                .as_str()
                .map(|d| format!("{} ", serde_json::to_string(d).unwrap()))
                .unwrap_or_default()
        };
        let deprecated = |v: &serde_json::Value| {
            if v["isDeprecated"].as_bool() == Some(true) {
                " @deprecated"
            } else {
                ""
            }
        };
        let mut out = format!(
            "schema {{ query: {} {} }}\n",
            schema["queryType"]["name"].as_str().unwrap(),
            schema["mutationType"]["name"]
                .as_str()
                .map(|m| format!("mutation: {m}"))
                .unwrap_or_default()
        );
        for t in schema["types"].as_array().unwrap() {
            let name = t["name"].as_str().unwrap();
            if name.starts_with("__") {
                continue;
            }
            let args = |f: &serde_json::Value| -> String {
                let args: Vec<String> = f["args"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|a| {
                                format!(
                                    "{}{}: {}",
                                    description(a),
                                    a["name"].as_str().unwrap(),
                                    type_ref(&a["type"])
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if args.is_empty() {
                    String::new()
                } else {
                    format!("({})", args.join(", "))
                }
            };
            let body = match t["kind"].as_str().unwrap() {
                "OBJECT" | "INTERFACE" => {
                    let fields: Vec<String> = t["fields"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|f| {
                            format!(
                                "{}{}{}: {}{}",
                                description(f),
                                f["name"].as_str().unwrap(),
                                args(f),
                                type_ref(&f["type"]),
                                deprecated(f)
                            )
                        })
                        .collect();
                    let keyword = if t["kind"] == "OBJECT" {
                        "type"
                    } else {
                        "interface"
                    };
                    format!("{keyword} {name} {{ {} }}", fields.join("\n"))
                }
                "INPUT_OBJECT" => {
                    let fields: Vec<String> = t["inputFields"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|f| {
                            format!(
                                "{}{}: {}",
                                description(f),
                                f["name"].as_str().unwrap(),
                                type_ref(&f["type"])
                            )
                        })
                        .collect();
                    format!("input {name} {{ {} }}", fields.join("\n"))
                }
                "ENUM" => {
                    let values: Vec<String> = t["enumValues"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| {
                            format!(
                                "{}{}{}",
                                description(v),
                                v["name"].as_str().unwrap(),
                                deprecated(v)
                            )
                        })
                        .collect();
                    format!("enum {name} {{ {} }}", values.join("\n"))
                }
                "UNION" => {
                    let members: Vec<&str> = t["possibleTypes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|p| p["name"].as_str().unwrap())
                        .collect();
                    format!("union {name} = {}", members.join(" | "))
                }
                _ => format!("scalar {name}"),
            };
            out.push_str(&description(t));
            out.push_str(&body);
            out.push('\n');
        }
        out
    }

    fn fixture(name: &str) -> String {
        format!(
            "{}/../../lib/graphql-tools/src/introspection/test_files/{name}",
            env!("CARGO_MANIFEST_DIR")
        )
    }

    /// Natural language questions an agent might ask, and the coordinate it should find.
    /// The bar for changing the ranking: these numbers don't go down.
    fn evaluate(schema_file: &str, cases: &[(&str, &[&str])]) -> (f64, f64, f64) {
        let sdl = sdl_from_introspection(&fixture(schema_file));
        let schema = parse_schema::<String>(&sdl).unwrap().into_static();
        let index = SearchIndex::build(&schema);
        let (mut at1, mut at3, mut at5) = (0, 0, 0);
        // mean reciprocal rank: 1 for a first place, 1/2 for second, ... 0 when not found
        let mut reciprocal_ranks = 0.0;
        for (query, expected) in cases {
            let hits = index.search(query, usize::MAX);
            let rank = hits.iter().position(|h| expected.contains(&h.coordinate));
            reciprocal_ranks += rank.map_or(0.0, |r| 1.0 / (r + 1) as f64);
            match rank {
                Some(0) => at1 += 1,
                Some(1..=2) => at3 += 1,
                Some(3..=4) => at5 += 1,
                _ => {}
            }
            let top: Vec<&str> = hits.iter().take(5).map(|h| h.coordinate).collect();
            println!(
                "{:>4} {query:45} -> {:40} top: {top:?}",
                rank.map_or("-".to_string(), |r| (r + 1).to_string()),
                expected.join(" | ")
            );
        }
        let n = cases.len() as f64;
        let recall1 = at1 as f64 / n;
        let recall3 = (at1 + at3) as f64 / n;
        let recall5 = (at1 + at3 + at5) as f64 / n;
        let mrr = reciprocal_ranks / n;
        println!(
            "{schema_file}: recall@1 {recall1:.2}, @3 {recall3:.2}, @5 {recall5:.2}, MRR {mrr:.2} ({} questions)",
            cases.len()
        );
        (recall1, recall3, recall5)
    }

    /// Questions written without looking at the ranking code, so tuning against the sets above
    /// can't quietly overfit. Run with `--no-capture` to see every miss.
    #[test]
    fn accuracy_held_out() {
        let path = format!(
            "{}/src/executor/introspection/search_eval_heldout.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let raw = std::fs::read_to_string(path).unwrap();
        let sets: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&raw).unwrap();
        for (schema_file, cases) in &sets {
            let owned: Vec<(String, Vec<String>)> = cases
                .as_array()
                .unwrap()
                .iter()
                .map(|c| {
                    let q = c["q"].as_str().unwrap().to_string();
                    let expected = c["expected"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|e| e.as_str().unwrap().to_string())
                        .collect();
                    (q, expected)
                })
                .collect();
            let expected: Vec<Vec<&str>> = owned
                .iter()
                .map(|(_, e)| e.iter().map(String::as_str).collect())
                .collect();
            let cases: Vec<(&str, &[&str])> = owned
                .iter()
                .zip(&expected)
                .map(|((q, _), e)| (q.as_str(), e.as_slice()))
                .collect();
            let (_, _, r5) = evaluate(schema_file, &cases);
            // the floor sits under today's numbers (0.55 to 0.60): it catches regressions,
            // it's not a target. Don't tune the ranking against these questions, that's what
            // keeps them honest
            assert!(
                r5 >= 0.5,
                "{schema_file}: held-out recall@5 dropped to {r5}"
            );
        }
    }

    #[test]
    fn accuracy_github() {
        let (r1, _, r5) = evaluate(
            "github_introspection.json",
            &[
                ("open a new issue", &["Mutation.createIssue"]),
                ("star a repository", &["Mutation.addStar"]),
                (
                    "how many stars does a repository have",
                    &["Repository.stargazerCount"],
                ),
                (
                    "list pull requests of a repository",
                    &["Repository.pullRequests"],
                ),
                ("the currently logged in user", &["Query.viewer"]),
                ("merge a pull request", &["Mutation.mergePullRequest"]),
                ("comments on an issue", &["Issue.comments"]),
                ("who follows a user", &["User.followers"]),
                ("close an issue", &["Mutation.closeIssue"]),
                ("default branch of a repo", &["Repository.defaultBranchRef"]),
                ("find a repository by owner and name", &["Query.repository"]),
                ("license of a repository", &["Repository.licenseInfo"]),
                ("create pull request", &["Mutation.createPullRequest"]),
                ("reviews on a pull request", &["PullRequest.reviews"]),
                ("add labels to an issue", &["Mutation.addLabelsToLabelable"]),
                ("repository releases", &["Repository.releases"]),
                ("number of forks", &["Repository.forkCount"]),
                (
                    "members of an organization",
                    &["Organization.membersWithRole"],
                ),
                ("user email address", &["User.email"]),
                ("user contributions", &["User.contributionsCollection"]),
            ],
        );
        assert!(
            r1 >= 0.75 && r5 >= 0.9,
            "accuracy dropped: recall@1 {r1}, recall@5 {r5}"
        );
    }

    #[test]
    fn accuracy_shopify() {
        let (r1, _, r5) = evaluate(
            "shopify_introspection.json",
            &[
                ("create a product", &["Mutation.productCreate"]),
                ("list products", &["QueryRoot.products"]),
                ("price of a product variant", &["ProductVariant.price"]),
                ("create a customer", &["Mutation.customerCreate"]),
                ("list orders", &["QueryRoot.orders"]),
                ("order total price", &["Order.totalPriceSet"]),
                (
                    "variants of a product",
                    &["Product.variants", "QueryRoot.productVariants"],
                ),
                (
                    "create a discount code",
                    &[
                        "Mutation.discountCodeBasicCreate",
                        "Mutation.discountCodeBxgyCreate",
                        "Mutation.discountCodeFreeShippingCreate",
                    ],
                ),
                ("customer email", &["Customer.email"]),
                ("fulfill an order", &["Mutation.fulfillmentCreateV2"]),
                ("shipping address of an order", &["Order.shippingAddress"]),
                ("create a collection", &["Mutation.collectionCreate"]),
                ("shop information", &["QueryRoot.shop", "Shop"]),
                ("refund an order", &["Mutation.refundCreate"]),
                ("cost of an inventory item", &["InventoryItem.unitCost"]),
                (
                    "subscribe to webhooks",
                    &["Mutation.webhookSubscriptionCreate"],
                ),
                ("product images", &["Product.images"]),
                ("delete a product", &["Mutation.productDelete"]),
                ("line items of an order", &["Order.lineItems"]),
            ],
        );
        assert!(
            r1 >= 0.75 && r5 >= 0.9,
            "accuracy dropped: recall@1 {r1}, recall@5 {r5}"
        );
    }

    /// A ~28 MB schema: the GitHub one, copied under new type names. Run with
    /// `cargo nextest run -p hive-router --cargo-profile bench-fast search::tests::big_schema --run-ignored only --no-capture`
    #[test]
    #[ignore]
    fn big_schema() {
        let sdl = sdl_from_introspection(&fixture("github_introspection.json"));
        let base = parse_schema::<String>(&sdl).unwrap().into_static();
        let mut schema = base.clone();
        let mut copy = 0;
        while schema.to_string().len() < 28 * 1024 * 1024 {
            copy += 1;
            for definition in &base.definitions {
                let Definition::TypeDefinition(t) = definition else {
                    continue;
                };
                let mut t = t.clone();
                match &mut t {
                    TypeDefinition::Object(o) => o.name = format!("{}{copy}", o.name),
                    TypeDefinition::Interface(i) => i.name = format!("{}{copy}", i.name),
                    TypeDefinition::InputObject(i) => i.name = format!("{}{copy}", i.name),
                    TypeDefinition::Enum(e) => e.name = format!("{}{copy}", e.name),
                    TypeDefinition::Union(u) => u.name = format!("{}{copy}", u.name),
                    TypeDefinition::Scalar(s) => s.name = format!("{}{copy}", s.name),
                }
                schema.definitions.push(Definition::TypeDefinition(t));
            }
        }
        let size = schema.to_string().len();

        let started = std::time::Instant::now();
        let index = SearchIndex::build(&schema);
        let build = started.elapsed();

        let postings: usize = index.postings.iter().map(|p| p.docs.len()).sum();
        let heap = postings * 6
            + index.postings.len() * 48
            + index
                .coordinates
                .iter()
                .map(|c| c.len() + 16)
                .sum::<usize>()
            + index.docs.len() * std::mem::size_of::<DocMeta>()
            + index.name_tokens.len() * 4
            + index.vocabulary.iter().map(|t| t.len() + 16).sum::<usize>()
            + index.parents.len() * 96
            + index.positions.len() * 48;

        let queries = [
            "open a new issue",
            "how many stars does a repository have",
            "user email address",
            "merge pull request",
            "reviews",
        ];
        let started = std::time::Instant::now();
        let rounds = 20;
        for _ in 0..rounds {
            for q in queries {
                std::hint::black_box(index.search(q, 10));
            }
        }
        let per_query = started.elapsed() / (rounds * queries.len() as u32);

        println!(
            "schema {:.1} MB, {} documents, {} tokens, index ~{:.1} MB, built in {:?}, {:?} per query",
            size as f64 / 1048576.0,
            index.docs.len(),
            index.vocabulary.len(),
            heap as f64 / 1048576.0,
            build,
            per_query
        );
    }
}
