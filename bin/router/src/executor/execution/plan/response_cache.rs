//! The response cache's side of plan execution: where cached entities land in a
//! response, and the cached variants of fetch jobs.

use std::collections::BTreeSet;
use std::sync::Arc;

use ahash::HashMap as AHashMap;
use http::HeaderMap;
use smallvec::{smallvec, SmallVec};
use sonic_rs::JsonValueTrait;

use super::{
    AliasBatchState, AliasIndex, AliasPathState, BatchFetchErrors, BatchGroups, BatchMerge,
    ExecutionJob, Executor, JobResults, PrepareExecutionJobOpts,
};
use crate::executor::execution::context::{ContextGroup, EntityRef, TargetEntities};
use crate::executor::execution::error::PlanExecutionError;
use crate::executor::introspection::schema::SchemaMetadata;
use crate::executor::response::{
    graphql_error::GraphQLError, subgraph_response::SubgraphResponse, value::Value,
};
use crate::query_planner::ast::operation::SubgraphFetchOperation;
use crate::query_planner::planner::plan_nodes::{
    BatchFetchNode, FetchNode, FlattenNode, OperationDigest, UnbatchedFetch,
};
use crate::response_cache::{
    cdn::CdnTags,
    decision::StoreDecision,
    entity_hits_response,
    explain::{LookedUp, Read, Uncached},
    key::{CacheKeyPair, FetchKind, KeyBuilder, KeyParts},
    lifetimes::{FetchHints, HintSummary},
    policy::SubgraphPolicy,
    root_hit_response,
    store::CachedEntry,
    tags::{entity_tags_of, write_canonical, RootTagPlan, Tag, UnmatchedTags},
    EntitiesResponse, EntityMiss, FetchCachePlans, HitCdnTags, JobCache, RequestCache, RootMiss,
    ENTITIES,
};

/// Where each entity of a Flatten sits in one job's `_entities` response.
pub enum EntityPositions {
    /// Where each context group's entities start, if the request sent the group.
    Offsets(Vec<Option<usize>>),
    /// Entity by entity. The response cache sends only some entities.
    Table(PositionTable),
}

/// In a [`PositionTable`], an entity that isn't in the response.
const NOT_SENT: u32 = u32::MAX;

/// Where each entity sits in a response, context group by context group, in one flat list.
pub struct PositionTable {
    /// Where each group's entities start in `positions`, plus the end.
    starts: Vec<u32>,
    /// `NOT_SENT` for an entity that isn't in the response.
    positions: Vec<u32>,
}

impl PositionTable {
    /// A table where only `group`, of `group_count`, has entities.
    pub(super) fn only_group(group_count: usize, group: usize, positions: Vec<u32>) -> Self {
        let end = positions.len() as u32;
        Self {
            starts: (0..=group_count)
                .map(|start| if start <= group { 0 } else { end })
                .collect(),
            positions,
        }
    }

    fn group(&self, group: usize) -> &[u32] {
        match (self.starts.get(group), self.starts.get(group + 1)) {
            (Some(&start), Some(&end)) => &self.positions[start as usize..end as usize],
            _ => &[],
        }
    }

    #[inline]
    pub(super) fn get(&self, group: usize, index: usize) -> Option<usize> {
        let position = *self.group(group).get(index)?;
        (position != NOT_SENT).then_some(position as usize)
    }

    /// Takes in the next wave's table, whose entities start at `offset`. Each wave has its own
    /// groups.
    pub(super) fn absorb(&mut self, next: PositionTable, offset: usize) {
        let groups = self.starts.len().saturating_sub(1);
        let mut starts = Vec::with_capacity(groups + 1);
        let mut positions = Vec::with_capacity(self.positions.len() + next.positions.len());
        for group in 0..groups {
            starts.push(positions.len() as u32);
            positions.extend_from_slice(self.group(group));
            positions.extend(next.group(group).iter().map(|&position| {
                if position == NOT_SENT {
                    NOT_SENT
                } else {
                    position + offset as u32
                }
            }));
        }
        starts.push(positions.len() as u32);
        *self = Self { starts, positions };
    }
}

impl EntityPositions {
    /// Takes in the positions of the next wave of an aliased request, whose entities start at
    /// `offset`.
    pub(super) fn absorb(&mut self, next: EntityPositions, offset: usize) {
        match (self, next) {
            (EntityPositions::Offsets(merged), EntityPositions::Offsets(next)) => {
                for (merged, next) in merged.iter_mut().zip(next) {
                    if let Some(next) = next {
                        *merged = Some(next + offset);
                    }
                }
            }
            (EntityPositions::Table(merged), EntityPositions::Table(next)) => {
                merged.absorb(next, offset)
            }
            _ => unreachable!("every wave of a batch is cached, or none is"),
        }
    }

    /// Where an entity sits in the response.
    #[inline]
    pub(super) fn get(&self, entity: Option<EntityRef>) -> Option<usize> {
        let EntityRef::Fetched {
            context_group,
            index,
        } = entity?
        else {
            return None;
        };
        let (group, index) = (context_group as usize, index as usize);
        match self {
            EntityPositions::Offsets(offsets) => Some((*offsets.get(group)?)? + index),
            EntityPositions::Table(table) => table.get(group, index),
        }
    }
}

/// The representations of an entity fetch, alias by alias and context group by group, as one
/// flat list of slots. A Flatten is one alias.
#[derive(Clone)]
pub(super) struct EntitySlots {
    /// Where each alias's groups start in `groups`, plus the end.
    aliases: Vec<u32>,
    /// Where each group's slots start, alias by alias, plus the end.
    groups: Vec<u32>,
}

impl EntitySlots {
    fn new<'a, 'g: 'a>(aliases: impl IntoIterator<Item = &'a [ContextGroup<'g>]>) -> Self {
        Self::from_counts(aliases.into_iter().map(|groups| {
            groups
                .iter()
                .map(|group| group.spans.len())
                .collect::<SmallVec<[usize; 4]>>()
        }))
    }

    fn from_counts<C: AsRef<[usize]>>(aliases: impl IntoIterator<Item = C>) -> Self {
        let mut alias_starts = vec![0];
        let mut group_starts = vec![0];
        for counts in aliases {
            for count in counts.as_ref() {
                group_starts.push(group_starts[group_starts.len() - 1] + *count as u32);
            }
            alias_starts.push(group_starts.len() as u32 - 1);
        }
        Self {
            aliases: alias_starts,
            groups: group_starts,
        }
    }

    fn len(&self) -> usize {
        self.groups.last().copied().unwrap_or_default() as usize
    }

    fn group_count(&self, alias: usize) -> usize {
        (self.aliases[alias + 1] - self.aliases[alias]) as usize
    }

    /// The slots of `alias`'s groups in `groups`. Groups past its last one are empty.
    pub(super) fn range(
        &self,
        alias: usize,
        groups: std::ops::Range<usize>,
    ) -> std::ops::Range<usize> {
        let first = self.aliases[alias] as usize;
        let count = self.group_count(alias);
        let at = |group: usize| self.groups[first + group.min(count)] as usize;
        at(groups.start)..at(groups.end)
    }

    fn alias_range(&self, alias: usize) -> std::ops::Range<usize> {
        self.range(alias, 0..usize::MAX)
    }

    /// The slot of an entity, if `alias` has it.
    fn slot(&self, alias: usize, group: usize, index: usize) -> Option<usize> {
        let range = self.range(alias, group..group + 1);
        (group < self.group_count(alias) && index < range.len()).then_some(range.start + index)
    }

    /// `alias`'s positions as a table, from slot-indexed `positions`.
    fn table(&self, alias: usize, positions: &[u32]) -> PositionTable {
        let first = self.aliases[alias] as usize;
        let starts = &self.groups[first..=first + self.group_count(alias)];
        PositionTable {
            starts: starts.iter().map(|start| start - starts[0]).collect(),
            positions: positions[self.alias_range(alias)].to_vec(),
        }
    }

    /// A Flatten's positions as a table: its one alias holds every slot.
    fn flatten_table(&self, positions: Vec<u32>) -> PositionTable {
        PositionTable {
            starts: self.groups.clone(),
            positions,
        }
    }
}

/// What one alias of an entity fetch is keyed by: the operation it sends unbatched, its
/// client variables, and its context groups.
struct KeyedAlias<'a, 'exec> {
    /// Its `_entities` field.
    name: &'a str,
    operation_digest: &'a OperationDigest,
    variable_usages: Option<&'exec BTreeSet<String>>,
    groups: &'a [ContextGroup<'exec>],
}

/// An entity fetch's lookup, slot by slot, for its explanation.
struct EntityLookup<'a, 'exec> {
    aliases: &'a [KeyedAlias<'a, 'exec>],
    slots: &'a EntitySlots,
    keys: &'a [Option<CacheKeyPair>],
    /// What the cache had.
    found: &'a [Option<Arc<CachedEntry>>],
    /// What's left of it.
    hits: &'a [Option<Arc<CachedEntry>>],
    /// Where each used hit sits, `NOT_SENT` for one that isn't used.
    positions: &'a [u32],
}

/// The misses of an entity fetch after its cache lookup.
struct EntityMisses {
    /// Each miss's key and tags, in slot order.
    keys: Vec<Option<CacheKeyPair>>,
    tags: Vec<Result<Vec<Tag>, UnmatchedTags>>,
    /// Where each alias's and group's misses start in `keys`.
    slots: EntitySlots,
    /// Each slot's index among its group's misses, `NOT_SENT` for a hit.
    positions: Vec<u32>,
}

impl EntityMisses {
    /// Moves out the keys and tags of `alias`'s misses in `groups`. Each goes out once.
    fn take(&mut self, alias: usize, groups: std::ops::Range<usize>, into: &mut EntityMiss) {
        let range = self.slots.range(alias, groups);
        into.keys
            .extend(self.keys[range.clone()].iter_mut().map(std::mem::take));
        into.tags.extend(
            self.tags[range]
                .iter_mut()
                .map(|tags| std::mem::replace(tags, Ok(Vec::new()))),
        );
    }
}

/// Aliases that share a representations variable send one list, so they must send the same
/// misses: an entity counts as a hit only when every alias sharing its variable hit it.
/// `hits` is by slot, `variables` by alias.
fn keep_shared_lists_equal<T>(hits: &mut [Option<T>], slots: &EntitySlots, variables: &[&str]) {
    for (first, variable) in variables.iter().enumerate() {
        let sharing: SmallVec<[usize; 4]> = (first..variables.len())
            .filter(|alias| variables[*alias] == *variable)
            .collect();
        // each set of sharers is handled once, from its first alias
        if sharing.len() < 2 || variables[..first].contains(variable) {
            continue;
        }
        for group in 0..slots.group_count(first) {
            for index in 0..slots.range(first, group..group + 1).len() {
                let all_hit = sharing.iter().all(|alias| {
                    slots
                        .slot(*alias, group, index)
                        .is_some_and(|slot| hits[slot].is_some())
                });
                if !all_hit {
                    for alias in &sharing {
                        if let Some(slot) = slots.slot(*alias, group, index) {
                            hits[slot] = None;
                        }
                    }
                }
            }
        }
    }
}

/// Where each hit sits in its alias's list of the hit response, by slot, and each alias's hits.
fn hit_positions<'e>(
    hits: &'e [Option<Arc<CachedEntry>>],
    slots: &EntitySlots,
) -> (Vec<u32>, SmallVec<[Vec<&'e CachedEntry>; 4]>) {
    let mut positions = vec![NOT_SENT; hits.len()];
    let mut lists = SmallVec::new();
    for alias in 0..slots.aliases.len() - 1 {
        let mut list = Vec::new();
        for slot in slots.alias_range(alias) {
            if let Some(entry) = &hits[slot] {
                positions[slot] = list.len() as u32;
                list.push(entry.as_ref());
            }
        }
        lists.push(list);
    }
    (positions, lists)
}

/// Each entity's cache tags into the CDN header, or a mark that some couldn't be built.
pub(super) fn add_entity_cache_tags(
    cdn_tags: &mut crate::response_cache::cdn::CdnTags<'_>,
    tags: &[Result<Vec<Tag>, UnmatchedTags>],
) {
    for tags in tags {
        match tags {
            Ok(tags) => cdn_tags.add_cache_tags(tags.iter().filter_map(|tag| match tag {
                Tag::CacheTag { tag, .. } => Some(&**tag),
                _ => None,
            })),
            Err(_) => cdn_tags.mark_incomplete(),
        }
    }
}

/// Adds what a job holds to the CDN tags: its subgraph, the types it fetched, and a hit's
/// cache tags. A fetch that skipped the cache adds only its subgraph. Nothing else can purge
/// it, and its own `Cache-Control` decides if the CDN keeps it.
pub(super) fn add_cdn_tags<'exec>(cdn_tags: &mut CdnTags<'exec>, job: &mut ExecutionJob<'exec>) {
    let subgraph_name = job.subgraph_name();
    cdn_tags.add_subgraph(subgraph_name);
    match job {
        ExecutionJob::Fetch {
            cache: Some(JobCache::Hit(hit)),
            ..
        }
        | ExecutionJob::FlattenFetch {
            cache: Some(JobCache::Hit(hit)),
            ..
        }
        | ExecutionJob::BatchFetch {
            cache: Some(JobCache::Hit(hit)),
            ..
        } => {
            for type_name in &hit.type_names {
                cdn_tags.add_type(subgraph_name, type_name);
            }
            cdn_tags.add_cache_tags(hit.cache_tags.iter().flat_map(|tags| tags.iter()));
        }
        ExecutionJob::Fetch {
            cache: Some(JobCache::Miss(miss)),
            ..
        } => cdn_tags.add_type(subgraph_name, &miss.key.type_name),
        ExecutionJob::FlattenFetch {
            cache: Some(JobCache::Miss(miss)),
            ..
        }
        | ExecutionJob::BatchFetch {
            cache: Some(JobCache::Miss(miss)),
            ..
        } => {
            for key in miss.keys.iter().flatten() {
                cdn_tags.add_type(subgraph_name, &key.type_name);
            }
        }
        _ => {}
    }
}

/// What the response cache decided about a miss, kept until its response is merged and
/// stored.
pub(super) struct MissDecision<'exec> {
    cache: FetchCache<'exec>,
    subgraph_name: &'exec str,
    operation: &'exec SubgraphFetchOperation,
    plans: Arc<FetchCachePlans>,
    decision: StoreDecision,
}

impl MissDecision<'_> {
    fn hints(&self, metadata: &SchemaMetadata) -> Option<&FetchHints> {
        self.cache.request.fetch_hints(
            &self.plans,
            self.subgraph_name,
            self.cache.policy,
            self.operation,
            metadata,
        )
    }
}

/// What the CDN header needs from the hits.
fn hit_cdn_tags(keys: &[Option<CacheKeyPair>], hits: &[Option<Arc<CachedEntry>>]) -> HitCdnTags {
    HitCdnTags::new(
        keys.iter()
            .zip(hits)
            .filter_map(|(key, hit)| hit.as_ref().and(key.as_ref())),
        hits.iter().flatten().map(Arc::as_ref),
    )
}

/// The response cache for one fetch, when it's on for the subgraph.
#[derive(Clone, Copy)]
pub(super) struct FetchCache<'exec> {
    request: &'exec RequestCache<'exec>,
    policy: &'exec SubgraphPolicy,
    schema_hash: &'exec [u8; 32],
}

impl<'exec> Executor<'exec> {
    /// The response cache for a fetch to `subgraph_name`, when it's on for it.
    pub(super) fn cache_for(&self, subgraph_name: &str) -> Option<FetchCache<'exec>> {
        let request = self.response_cache?;
        Some(FetchCache {
            request,
            policy: request.policy(subgraph_name)?,
            schema_hash: self
                .schema_metadata
                .subgraph_schema_hashes
                .get(subgraph_name)?,
        })
    }

    /// Explains a fetch that doesn't go through the cache, when the client asked. `parts` are its
    /// `_entities` fields and how many entities each asks for, the ones with none are left out.
    pub(super) fn explain_uncached<'p>(
        &self,
        subgraph_name: &str,
        kind: FetchKind,
        operation: &SubgraphFetchOperation,
        parts: impl IntoIterator<Item = (&'p str, usize)>,
        why: Uncached,
    ) {
        let Some(explanation) = self.response_cache.and_then(RequestCache::explanation) else {
            return;
        };
        for (alias, count) in parts.into_iter().filter(|(_, count)| *count > 0) {
            explanation.uncached(
                subgraph_name,
                kind,
                &operation.document_str,
                alias,
                count,
                why,
            );
        }
    }

    /// Explains the lookup of an entity fetch, when the client asked.
    fn explain_entities(
        &self,
        cache: FetchCache<'exec>,
        subgraph_name: &str,
        operation: &SubgraphFetchOperation,
        plans: &FetchCachePlans,
        lookup: EntityLookup<'_, 'exec>,
    ) {
        let Some(explanation) = cache.request.explanation() else {
            return;
        };
        let EntityLookup {
            aliases,
            slots,
            keys,
            found,
            hits,
            positions,
        } = lookup;
        for (index, alias) in aliases.iter().enumerate() {
            let mut variables: Vec<&str> = alias
                .variable_usages
                .into_iter()
                .flatten()
                .map(String::as_str)
                .chain(
                    alias
                        .groups
                        .iter()
                        .flat_map(|group| group.variables.iter().map(|(name, _)| *name)),
                )
                .collect();
            variables.sort_unstable();
            variables.dedup();
            let entries = slots.alias_range(index).filter_map(|slot| {
                let read = match (&found[slot], &hits[slot]) {
                    (_, Some(hit)) if positions[slot] != NOT_SENT => Read::Hit(hit),
                    (_, Some(_)) => Read::Unreadable,
                    (Some(_), None) => Read::MissedByAnotherAlias,
                    (None, None) if cache.request.skips_read() => Read::Skipped,
                    (None, None) => Read::Miss,
                };
                Some((keys[slot].as_ref()?, read))
            });
            explanation.looked_up(
                &LookedUp {
                    subgraph_name,
                    operation: &operation.document_str,
                    alias: alias.name,
                    hints: cache.request.fetch_hints(
                        plans,
                        subgraph_name,
                        cache.policy,
                        operation,
                        self.schema_metadata,
                    ),
                    key_headers: &cache.policy.key_headers,
                },
                entries,
                &variables,
            );
        }
    }

    /// For a miss, decides whether and how long to store it, explains that, and sets the
    /// `Cache-Control` the client header merge sees. Runs before the job's response headers
    /// reach that merge.
    pub(super) fn decide_miss(&self, job: &mut ExecutionJob<'exec>) -> Option<MissDecision<'exec>> {
        let (had_credentials, plans) = job.cache_miss()?;
        let plans = Arc::clone(plans);
        let subgraph_name = job.subgraph_name();
        let fetch_cache = self.cache_for(subgraph_name)?;
        let (cache, policy) = (fetch_cache.request, fetch_cache.policy);
        let operation = job.operation();
        let fetch_hints = cache.fetch_hints(
            &plans,
            subgraph_name,
            policy,
            operation,
            self.schema_metadata,
        );
        let entries = job.missed_entries();
        let hints = fetch_hints.map(|fetch| {
            HintSummary::of(entries.iter().map(|(alias, pair)| match pair.kind {
                FetchKind::Root => fetch.root(),
                FetchKind::Entity => fetch.entity(alias, &pair.type_name),
            }))
        });
        let decision = cache.decide(
            subgraph_name,
            policy,
            had_credentials,
            job.response_ref(),
            hints,
            entries.len(),
            self.plugin_req_state
                .is_some_and(|state| !state.plugins.is_empty()),
        );
        cache.explain_response(entries.into_iter(), &decision, fetch_hints);
        if let Some(value) = decision.client_header.clone() {
            let headers = job
                .response_mut()
                .headers
                .get_or_insert_with(Default::default);
            Arc::make_mut(headers).insert(http::header::CACHE_CONTROL, value);
        }
        Some(MissDecision {
            cache: fetch_cache,
            subgraph_name,
            operation,
            plans,
            decision,
        })
    }

    /// Stores a root fetch's miss, and adds its tags to the CDN tags.
    pub(super) fn store_root_miss(
        &self,
        cdn_tags: Option<&mut CdnTags<'_>>,
        decided: &MissDecision<'exec>,
        miss: &RootMiss,
        response: &SubgraphResponse,
    ) {
        let MissDecision {
            cache: FetchCache {
                request, policy, ..
            },
            subgraph_name,
            ..
        } = *decided;
        // a miss the router doesn't store can still be stored by a CDN, so its tags are built
        // for the CDN header all the same
        if !request.will_store(&decided.decision) && cdn_tags.is_none() {
            return;
        }
        let tags = self.root_tags(
            &subgraph_name.into(),
            policy.indexes.entity,
            &miss.plans,
            decided.operation,
            response,
        );
        if let Some(cdn_tags) = cdn_tags {
            add_entity_cache_tags(cdn_tags, std::slice::from_ref(&tags));
        }
        request.store_root(
            subgraph_name,
            policy,
            miss,
            &decided.decision,
            decided.hints(self.schema_metadata),
            response,
            tags,
        );
    }

    /// Stores a Flatten's misses, and adds their tags to the CDN tags.
    pub(super) fn store_flatten_miss(
        &self,
        cdn_tags: Option<&mut CdnTags<'_>>,
        decided: &MissDecision<'exec>,
        miss: EntityMiss,
        errors: Option<&[GraphQLError]>,
        entities: &[Value],
    ) {
        if let Some(cdn_tags) = cdn_tags {
            add_entity_cache_tags(cdn_tags, &miss.tags);
        }
        decided.cache.request.store_entities(
            decided.subgraph_name,
            decided.cache.policy,
            &decided.decision,
            decided.hints(self.schema_metadata),
            EntitiesResponse {
                alias: ENTITIES,
                keys: &miss.keys,
                errors,
                entities,
                tags: miss.tags,
                headers: &miss.headers,
            },
        );
    }

    /// Stores a BatchFetch's misses alias by alias, and adds their tags to the CDN tags. A
    /// miss's keys and tags are in alias order, `entity_count` of each.
    pub(super) fn store_batch_miss(
        &self,
        cdn_tags: Option<&mut CdnTags<'_>>,
        decided: &MissDecision<'exec>,
        miss: EntityMiss,
        aliases: &[AliasBatchState<'exec>],
        errors: &BatchFetchErrors,
        entities_by_alias: &AHashMap<AliasIndex, Vec<Value<'exec>>>,
    ) {
        if let Some(cdn_tags) = cdn_tags {
            add_entity_cache_tags(cdn_tags, &miss.tags);
        }
        // an error that points to no alias could be about any entity
        if !errors.unmatched.is_empty() {
            return;
        }
        let mut keys = miss.keys.as_slice();
        let mut tags = miss.tags.into_iter();
        for (alias_index, alias_state) in aliases.iter().enumerate() {
            let count = alias_state.entity_count.min(keys.len());
            let (alias_keys, rest) = keys.split_at(count);
            keys = rest;
            let alias_tags: Vec<_> = tags.by_ref().take(count).collect();
            let alias_index = AliasIndex(alias_index);
            let Some(entities) = entities_by_alias.get(&alias_index) else {
                continue;
            };
            if count > 0 {
                decided.cache.request.store_entities(
                    decided.subgraph_name,
                    decided.cache.policy,
                    &decided.decision,
                    decided.hints(self.schema_metadata),
                    EntitiesResponse {
                        alias: &alias_state.alias_spec.alias,
                        keys: alias_keys,
                        errors: errors.by_alias_index.get(&alias_index).map(Vec::as_slice),
                        entities,
                        tags: alias_tags,
                        headers: &miss.headers,
                    },
                );
            }
        }
    }

    /// The tags of an entity entry built from its representation: its `@key`s when
    /// `entity_index`, and its `@cacheTag`s. The write adds its subgraph and type. `Err` when a
    /// `@cacheTag` can't be built.
    fn entity_tags(
        &self,
        subgraph: &Arc<str>,
        entity_index: bool,
        representation: &[u8],
    ) -> Result<Vec<Tag>, UnmatchedTags> {
        let formats = &self.schema_metadata.cache_tag_formats;
        let mut tags = Vec::new();
        // cache tags are always built, but only an entity `@cacheTag` reads the representation
        if !entity_index && !formats.has_entity_formats(subgraph) {
            return Ok(tags);
        }
        let representation: sonic_rs::Value =
            sonic_rs::from_slice(representation).map_err(|_| UnmatchedTags)?;
        let typename = representation
            .get("__typename")
            .and_then(|typename| typename.as_str())
            .ok_or(UnmatchedTags)?;
        if entity_index {
            let keys = self
                .schema_metadata
                .entity_keys
                .shapes_of_subgraph(subgraph);
            entity_tags_of(typename, &representation, keys, &mut tags);
        }
        formats.entity_tags(subgraph, typename, &representation, &mut tags)?;
        Ok(tags)
    }

    /// The tags of a root entry built from its data: the entities in it when `entity_index`,
    /// and the `@cacheTag`s of its root fields. The write adds its subgraph and root type.
    pub(super) fn root_tags(
        &self,
        subgraph: &Arc<str>,
        entity_index: bool,
        plans: &FetchCachePlans,
        operation: &SubgraphFetchOperation,
        response: &SubgraphResponse,
    ) -> Result<Vec<Tag>, UnmatchedTags> {
        // the fetch can select `@inaccessible` fields
        let metadata = self.schema_metadata.whole();
        let keys = self
            .schema_metadata
            .entity_keys
            .shapes_of_subgraph(subgraph);
        let root_operation = plans
            .tag_plan
            .get_or_init(|| RootTagPlan::compile(&operation.document_str, metadata, keys, subgraph))
            .as_ref()
            .ok_or(UnmatchedTags)?;
        let mut tags = if entity_index {
            root_operation.entity_tags(&response.data, metadata, keys)
        } else {
            Vec::new()
        };
        // cache tags are always built, whatever the indexes
        root_operation.cache_tags(
            &self.schema_metadata.cache_tag_formats,
            subgraph,
            self.variable_values.as_ref(),
            &mut tags,
        )?;
        Ok(tags)
    }

    /// Rule 4 of the store decision: the request identifies a user.
    /// Whether the subgraph can tell who's asking. RFC 9111 3.5 only names `Authorization`,
    /// but a session cookie identifies a user just as well.
    fn had_credentials(&self, headers: &HeaderMap) -> bool {
        headers.contains_key(http::header::AUTHORIZATION)
            || headers.contains_key(http::header::PROXY_AUTHORIZATION)
            || headers.contains_key(http::header::COOKIE)
            || self.jwt_forwarding_plan.is_some()
    }

    /// The URL the fetch goes to, for the cache key. `None` when it can't be resolved: the
    /// fetch then skips the cache and fails as it would without it.
    // ponytail: an endpoint expression runs again when the request is sent, so a
    // non-deterministic one only costs hits. pass the resolved URL down if that matters
    fn cache_endpoint(&self, subgraph_name: &str) -> Option<Arc<str>> {
        self.executors
            .resolve_endpoint(subgraph_name, self.client_request)
            .ok()
    }

    /// Every variable the fetch uses, sorted by name, serialized for the cache key with object
    /// fields sorted, so the order a client sent them in never splits entries. `None` for one
    /// the request left out.
    fn key_variables(
        &self,
        usages: Option<&'exec BTreeSet<String>>,
    ) -> Vec<(&'exec str, Option<Vec<u8>>)> {
        let values = self.variable_values.as_ref();
        usages
            .into_iter()
            .flatten()
            .map(|name| {
                let value = values
                    .and_then(|values| values.get(name.as_str()))
                    .map(|value| {
                        let mut out = Vec::new();
                        write_canonical(value, &mut out);
                        out
                    });
                (name.as_str(), value)
            })
            .collect()
    }

    /// A root fetch through the cache: a hit skips the subgraph, a miss is sent as usual and
    /// carries what's needed to store its response.
    pub(super) async fn prepare_cached_fetch_job(
        &self,
        cache: FetchCache<'exec>,
        plans: &Arc<FetchCachePlans>,
        opts: PrepareExecutionJobOpts<'exec>,
    ) -> Result<ExecutionJob<'exec>, PlanExecutionError> {
        let subgraph_name = opts.subgraph_name;
        let Some(endpoint) = self.cache_endpoint(subgraph_name) else {
            return self.prepare_execution_job(opts).await;
        };
        let headers = self.subgraph_request_headers(subgraph_name, opts.affected_path)?;
        let variables = self.key_variables(opts.variable_usages);
        let variables: Vec<(&str, Option<&[u8]>)> = variables
            .iter()
            .map(|(name, value)| (*name, value.as_deref()))
            .collect();
        let pair = KeyBuilder::new(KeyParts {
            subgraph_name,
            endpoint: &endpoint,
            schema_hash: cache.schema_hash,
            operation: &plans.digest.0,
            variables: &variables,
            request_headers: &headers,
            key_headers: &cache.policy.key_headers,
            scope: cache.request.scope_id(cache.policy),
        })
        .root(self.schema_metadata.query_type());

        let hit = cache
            .request
            .lookup(subgraph_name, &[&pair], &headers)
            .await
            .pop()
            .flatten();
        let hit_response = hit
            .as_ref()
            .and_then(|entry| root_hit_response(entry, opts.custom_scalar_paths));
        cache.request.record_hits(
            subgraph_name,
            FetchKind::Root,
            1,
            usize::from(hit_response.is_some()),
        );
        if let Some(explanation) = cache.request.explanation() {
            let read = match (&hit, &hit_response) {
                (Some(entry), Some(_)) => Read::Hit(entry),
                (Some(_), None) => Read::Unreadable,
                (None, _) if cache.request.skips_read() => Read::Skipped,
                (None, _) => Read::Miss,
            };
            let names: Vec<&str> = variables.iter().map(|(name, _)| *name).collect();
            explanation.looked_up(
                &LookedUp {
                    subgraph_name,
                    operation: &opts.operation.document_str,
                    alias: "",
                    hints: cache.request.fetch_hints(
                        plans,
                        subgraph_name,
                        cache.policy,
                        opts.operation,
                        self.schema_metadata,
                    ),
                    key_headers: &cache.policy.key_headers,
                },
                std::iter::once((&pair, read)),
                &names,
            );
        }
        if let (Some(entry), Some(response)) = (hit, hit_response) {
            return Ok(ExecutionJob::Fetch {
                subgraph_name,
                operation: opts.operation,
                response,
                output_rewrites: opts.output_rewrites,
                merge_path: opts.affected_path,
                cache: cache
                    .request
                    .collects_cdn_tags()
                    .then(|| JobCache::Hit(HitCdnTags::new([&pair], [entry.as_ref()]))),
            });
        }

        let had_credentials = self.had_credentials(&headers);
        let miss_headers = Arc::new(headers.clone());
        let mut job = self
            .prepare_execution_job(PrepareExecutionJobOpts {
                headers: Some(headers),
                ..opts
            })
            .await?;
        if let ExecutionJob::Fetch { cache, .. } = &mut job {
            *cache = Some(JobCache::Miss(RootMiss {
                key: pair,
                plans: Arc::clone(plans),
                had_credentials,
                headers: miss_headers,
            }));
        }
        Ok(job)
    }

    /// An entity fetch through the cache. Every representation is looked up in one round
    /// trip. The hits become one job, the misses are sent as usual, and both are merged like
    /// any other response.
    pub(super) async fn prepare_cached_flatten_job(
        &self,
        cache: FetchCache<'exec>,
        flatten_node: &'exec FlattenNode,
        fetch_node: &'exec FetchNode,
        mut groups: Vec<ContextGroup<'exec>>,
        target_entities: TargetEntities,
    ) -> JobResults<'exec> {
        let subgraph_name = fetch_node.service_name.as_str();
        let headers =
            match self.subgraph_request_headers(subgraph_name, Some(flatten_node.path.as_ref())) {
                Ok(headers) => headers,
                Err(error) => return smallvec![Err(error)],
            };
        let had_credentials = self.had_credentials(&headers);
        let miss_headers = Arc::new(headers.clone());
        let plans = fetch_node.response_cache.get(&fetch_node.operation);
        let slots = EntitySlots::new([groups.as_slice()]);
        let aliases = [KeyedAlias {
            name: ENTITIES,
            operation_digest: &plans.digest,
            variable_usages: fetch_node.variable_usages.as_ref(),
            groups: groups.as_slice(),
        }];
        let (keys, hits) = self
            .look_up_entities(cache, subgraph_name, &headers, &aliases, &slots)
            .await;

        let (mut hit_positions, hit_lists) = hit_positions(&hits, &slots);
        // a Flatten has one alias
        let hit_response = entity_hits_response(
            &[(ENTITIES, hit_lists[0].as_slice())],
            fetch_node.custom_scalar_paths.as_ref(),
        );
        if hit_response.is_none() {
            hit_positions.fill(NOT_SENT);
        }
        // hits that go to the subgraph after all count as misses
        cache.request.record_hits(
            subgraph_name,
            FetchKind::Entity,
            keys.iter().flatten().count(),
            hit_positions.iter().filter(|p| **p != NOT_SENT).count(),
        );
        self.explain_entities(
            cache,
            subgraph_name,
            &fetch_node.operation,
            plans,
            EntityLookup {
                aliases: &aliases,
                slots: &slots,
                keys: &keys,
                found: &hits,
                hits: &hits,
                positions: &hit_positions,
            },
        );
        let hit_cdn_tags = cache
            .request
            .collects_cdn_tags()
            .then(|| JobCache::Hit(hit_cdn_tags(&keys, &hits)));

        // the misses go out like an uncached Flatten
        let mut misses = self.split_misses(
            subgraph_name,
            cache.policy.indexes.entity,
            groups.iter_mut(),
            &slots,
            keys,
            &hit_positions,
        );
        let mut jobs = JobResults::new();
        if let Some(response) = hit_response {
            jobs.push(Ok(ExecutionJob::FlattenFetch {
                operation: &fetch_node.operation,
                flatten_node_path: &flatten_node.path,
                response,
                subgraph_name,
                target_entities: Arc::clone(&target_entities),
                positions: EntityPositions::Table(slots.flatten_table(hit_positions)),
                output_rewrites: fetch_node.output_rewrites.as_deref(),
                cache: hit_cdn_tags,
            }));
        }

        let requests: Vec<_> = self
            .prepare_flatten_requests(fetch_node, groups)
            .into_iter()
            .map(|request| {
                let offsets = &request.merge;
                // each miss's position in this request's response, slot by slot
                let mut positions = vec![NOT_SENT; slots.len()];
                let mut miss = EntityMiss {
                    keys: Vec::new(),
                    plans: Arc::clone(plans),
                    had_credentials,
                    tags: Vec::new(),
                    headers: Arc::clone(&miss_headers),
                };
                // the response holds the groups it sent, in group order. A group goes out in
                // one request only, so its keys and tags move there.
                for (group, offset) in offsets
                    .iter()
                    .enumerate()
                    .filter_map(|(group, offset)| Some((group, (*offset)?)))
                {
                    let range = slots.range(0, group..group + 1);
                    for (position, miss) in positions[range.clone()]
                        .iter_mut()
                        .zip(&misses.positions[range])
                    {
                        if *miss != NOT_SENT {
                            *position = *miss + offset as u32;
                        }
                    }
                    misses.take(0, group..group + 1, &mut miss);
                }
                self.flatten_request_job(
                    flatten_node,
                    fetch_node,
                    request,
                    Arc::clone(&target_entities),
                    Some(EntityPositions::Table(slots.flatten_table(positions))),
                    Some((headers.clone(), miss)),
                )
            })
            .collect();
        jobs.extend(
            futures::future::join_all(requests)
                .await
                .into_iter()
                .flatten(),
        );
        jobs
    }

    /// A BatchFetch through the cache, like [`Self::prepare_cached_flatten_job`] for each
    /// alias. Every representation of every alias is looked up in one round trip. The hits
    /// become one job, the misses go out in the usual waves, and an alias with no misses
    /// sends no representations.
    pub(super) async fn prepare_cached_batch_job(
        &self,
        cache: FetchCache<'exec>,
        batch_fetch_node: &'exec BatchFetchNode,
        unbatched: Vec<&'exec UnbatchedFetch>,
        mut prepared: BatchGroups<'exec>,
    ) -> JobResults<'exec> {
        let subgraph_name = batch_fetch_node.service_name.as_str();
        let batch_aliases = &batch_fetch_node.entity_batch.aliases;
        let headers = match self.subgraph_request_headers(subgraph_name, None) {
            Ok(headers) => headers,
            Err(error) => return smallvec![Err(error)],
        };
        let had_credentials = self.had_credentials(&headers);
        let miss_headers = Arc::new(headers.clone());
        // keys come from the unbatched fetches, hints from the batch's own operation
        let plans = batch_fetch_node
            .response_cache
            .get(&batch_fetch_node.operation);
        let slots = EntitySlots::new(prepared.iter().map(|(groups, _)| groups.as_slice()));
        // an alias is keyed by the fetch it was merged from, like that fetch would be as a
        // Flatten, so the two share entries
        let aliases: Vec<_> = unbatched
            .iter()
            .zip(&prepared)
            .zip(batch_aliases)
            .map(|((unbatched, (groups, _)), alias)| KeyedAlias {
                name: &alias.alias,
                operation_digest: &unbatched.operation_digest,
                variable_usages: unbatched.variable_usages.as_ref(),
                groups: groups.as_slice(),
            })
            .collect();
        let (keys, mut hits) = self
            .look_up_entities(cache, subgraph_name, &headers, &aliases, &slots)
            .await;
        let variables: SmallVec<[&str; 4]> = batch_aliases
            .iter()
            .map(|alias| alias.representations_variable_name.as_str())
            .collect();
        let found = cache.request.explanation().map(|_| hits.clone());
        keep_shared_lists_equal(&mut hits, &slots, &variables);

        let (mut hit_positions, hit_lists) = hit_positions(&hits, &slots);
        let named_lists: Vec<(&str, &[&CachedEntry])> = batch_aliases
            .iter()
            .zip(&hit_lists)
            .filter(|(_, hits)| !hits.is_empty())
            .map(|(alias_spec, hits)| (alias_spec.alias.as_str(), hits.as_slice()))
            .collect();
        let hit_response =
            entity_hits_response(&named_lists, batch_fetch_node.custom_scalar_paths.as_ref());
        if hit_response.is_none() {
            hit_positions.fill(NOT_SENT);
        }
        // hits that go to the subgraph after all count as misses
        cache.request.record_hits(
            subgraph_name,
            FetchKind::Entity,
            keys.iter().flatten().count(),
            hit_positions.iter().filter(|p| **p != NOT_SENT).count(),
        );
        self.explain_entities(
            cache,
            subgraph_name,
            &batch_fetch_node.operation,
            plans,
            EntityLookup {
                aliases: &aliases,
                slots: &slots,
                keys: &keys,
                found: found.as_deref().unwrap_or(&hits),
                hits: &hits,
                positions: &hit_positions,
            },
        );
        let hit_cdn_tags = cache
            .request
            .collects_cdn_tags()
            .then(|| JobCache::Hit(hit_cdn_tags(&keys, &hits)));

        let mut misses = self.split_misses(
            subgraph_name,
            cache.policy.indexes.entity,
            prepared
                .iter_mut()
                .flat_map(|(groups, _)| groups.iter_mut()),
            &slots,
            keys,
            &hit_positions,
        );

        let mut jobs = JobResults::new();
        if let Some(response) = hit_response {
            let aliases = batch_aliases
                .iter()
                .zip(&prepared)
                .zip(&hit_lists)
                .enumerate()
                .filter(|(_, (_, hits))| !hits.is_empty())
                .map(
                    |(alias, ((alias_spec, (_, path_entities)), hits))| AliasBatchState {
                        alias_spec,
                        entity_count: hits.len(),
                        positions: EntityPositions::Table(slots.table(alias, &hit_positions)),
                        paths: alias_spec
                            .merge_paths
                            .iter()
                            .zip(path_entities)
                            .map(|(merge_path, target_entities)| AliasPathState {
                                merge_path,
                                target_entities: Arc::clone(target_entities),
                            })
                            .collect(),
                    },
                )
                .collect();
            jobs.push(Ok(ExecutionJob::BatchFetch {
                subgraph_name,
                operation: &batch_fetch_node.operation,
                response,
                aliases,
                cache: hit_cdn_tags,
            }));
        }

        let waves = Self::batch_waves(
            &batch_fetch_node.entity_batch,
            prepared,
            Some((&slots, &misses.positions)),
        );
        // the context group each wave sends, by position
        let wave_groups: Vec<usize> = waves.iter().map(|wave| wave.wave).collect();
        let requests: Vec<_> = self
            .prepare_batch_requests(batch_fetch_node, waves)
            .into_iter()
            .map(|request| {
                // each alias's misses, in the order its entities come back: wave by wave. The
                // groups between the request's first and last wave that it skips have no
                // misses, so each alias's misses are one run.
                let BatchMerge { aliases, waves } = &request.merge;
                let groups = wave_groups[waves.start]..wave_groups[waves.end - 1] + 1;
                let mut miss = EntityMiss {
                    keys: Vec::new(),
                    plans: Arc::clone(plans),
                    had_credentials,
                    tags: Vec::new(),
                    headers: Arc::clone(&miss_headers),
                };
                for index in 0..aliases.len() {
                    misses.take(index, groups.clone(), &mut miss);
                }
                self.batch_request_job(batch_fetch_node, request, Some((headers.clone(), miss)))
            })
            .collect();
        jobs.extend(
            futures::future::join_all(requests)
                .await
                .into_iter()
                .flatten(),
        );
        jobs
    }

    /// Keys every representation of an entity fetch and looks them all up in one round trip.
    /// `aliases` hold each alias's operation digest, client variables and context groups, a
    /// group's context values are part of its keys. Returns each slot's key and hit.
    async fn look_up_entities(
        &self,
        cache: FetchCache<'exec>,
        subgraph_name: &str,
        headers: &HeaderMap,
        aliases: &[KeyedAlias<'_, 'exec>],
        slots: &EntitySlots,
    ) -> (Vec<Option<CacheKeyPair>>, Vec<Option<Arc<CachedEntry>>>) {
        let Some(endpoint) = self.cache_endpoint(subgraph_name) else {
            return (vec![None; slots.len()], vec![None; slots.len()]);
        };
        let scope = cache.request.scope_id(cache.policy);
        let mut keys = Vec::with_capacity(slots.len());
        for alias in aliases {
            let usages = self.key_variables(alias.variable_usages);
            for group in alias.groups {
                let mut variables: Vec<(&str, Option<&[u8]>)> = usages
                    .iter()
                    .map(|(name, value)| (*name, value.as_deref()))
                    .chain(
                        group
                            .variables
                            .iter()
                            .map(|(name, value)| (*name, Some(value.as_slice()))),
                    )
                    .collect();
                variables.sort_unstable_by_key(|(name, _)| *name);
                let mut builder = KeyBuilder::new(KeyParts {
                    subgraph_name,
                    endpoint: &endpoint,
                    schema_hash: cache.schema_hash,
                    operation: &alias.operation_digest.0,
                    variables: &variables,
                    request_headers: headers,
                    key_headers: &cache.policy.key_headers,
                    scope,
                });
                keys.extend(
                    group
                        .spans
                        .iter()
                        .map(|span| builder.entity(&group.representations[span.clone()])),
                );
            }
        }
        let (keyed, lookup): (Vec<usize>, Vec<&CacheKeyPair>) = keys
            .iter()
            .enumerate()
            .filter_map(|(slot, key)| Some((slot, key.as_ref()?)))
            .unzip();
        let found = cache.request.lookup(subgraph_name, &lookup, headers).await;
        let mut hits = vec![None; keys.len()];
        for (slot, entry) in keyed.into_iter().zip(found) {
            hits[slot] = entry;
        }
        (keys, hits)
    }

    /// Takes the misses out of `groups`, which run in slot order, renumbered. Their tags are
    /// built from the representations first.
    fn split_misses<'g>(
        &self,
        subgraph_name: &str,
        entity_index: bool,
        groups: impl Iterator<Item = &'g mut ContextGroup<'exec>>,
        slots: &EntitySlots,
        keys: Vec<Option<CacheKeyPair>>,
        hit_positions: &[u32],
    ) -> EntityMisses
    where
        'exec: 'g,
    {
        let mut misses = EntityMisses {
            keys: Vec::new(),
            tags: Vec::new(),
            slots: EntitySlots {
                aliases: slots.aliases.clone(),
                groups: Vec::with_capacity(slots.groups.len()),
            },
            positions: vec![NOT_SENT; slots.len()],
        };
        misses.slots.groups.push(0);
        // tags are only read to store the entity or to fill the CDN header
        let needs_tags = self
            .response_cache
            .is_some_and(|cache| cache.writes() || cache.collects_cdn_tags());
        let subgraph: Arc<str> = subgraph_name.into();
        let mut keys = keys.into_iter();
        let mut slot = 0;
        for group in groups {
            let first = slot;
            let mut kept = 0;
            for span in &group.spans {
                let key = keys.next().flatten();
                if hit_positions[slot] == NOT_SENT {
                    misses.positions[slot] = kept;
                    kept += 1;
                    misses.keys.push(key);
                    misses.tags.push(match needs_tags {
                        true => self.entity_tags(
                            &subgraph,
                            entity_index,
                            &group.representations[span.clone()],
                        ),
                        false => Ok(Vec::new()),
                    });
                }
                slot += 1;
            }
            // with no hit, the group is sent as it is
            if kept as usize != group.spans.len() {
                group.retain(|index| hit_positions[first + index] == NOT_SENT);
            }
            misses.slots.groups.push(misses.keys.len() as u32);
        }
        misses
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn aliases_sharing_a_variable_keep_the_same_misses() {
        use super::{keep_shared_lists_equal, EntitySlots};
        // aliases 0 and 2 share `a`, alias 1 has its own list. One group each.
        let slots = EntitySlots::from_counts([[3], [2], [3]]);
        let mut hits = vec![
            Some(1),
            Some(2),
            None, // alias 0
            Some(3),
            None, // alias 1
            Some(4),
            None,
            Some(5), // alias 2
        ];
        keep_shared_lists_equal(&mut hits, &slots, &["a", "b", "a"]);
        assert_eq!(
            hits,
            vec![Some(1), None, None, Some(3), None, Some(4), None, None]
        );
    }

    #[test]
    fn entity_slots_lay_out_aliases_and_groups() {
        use super::{EntitySlots, PositionTable, NOT_SENT};
        // alias 0: groups of 2 and 1, alias 1: one group of 3
        let slots = EntitySlots::from_counts([vec![2, 1], vec![3]]);
        assert_eq!(slots.len(), 6);
        assert_eq!(slots.range(0, 0..2), 0..3);
        assert_eq!(slots.range(0, 1..5), 2..3);
        assert_eq!(slots.range(1, 0..1), 3..6);
        assert_eq!(slots.range(1, 1..2), 6..6);
        assert_eq!(slots.slot(1, 0, 2), Some(5));
        assert_eq!(slots.slot(1, 1, 0), None);
        assert_eq!(slots.slot(0, 0, 2), None);

        let table = slots.table(0, &[0, NOT_SENT, 1, 9, 9, 9]);
        assert_eq!(table.get(0, 0), Some(0));
        assert_eq!(table.get(0, 1), None);
        assert_eq!(table.get(1, 0), Some(1));
        assert_eq!(table.get(2, 0), None);

        // two waves of an aliased request: the second starts at 2
        let mut merged = PositionTable::only_group(2, 0, vec![0, 1]);
        merged.absorb(PositionTable::only_group(2, 1, vec![NOT_SENT, 0]), 2);
        assert_eq!(merged.get(0, 1), Some(1));
        assert_eq!(merged.get(1, 0), None);
        assert_eq!(merged.get(1, 1), Some(2));
    }
}
