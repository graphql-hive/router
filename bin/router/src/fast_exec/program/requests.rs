//! Request templates: what each request sends, its dependencies, representations and @fromContext values.

use super::*;

/// The start of a request's JSON body, up to where its variables go
fn body_head(text: &str) -> Vec<u8> {
    let mut head = Vec::with_capacity(text.len() + 32);
    head.extend_from_slice(b"{\"query\":");
    json_string(&mut head, text);
    head.extend_from_slice(b",\"variables\":{");
    head
}

/// The requests request `i` waits for directly: the owners of its fetches' parents and extra
/// dependencies, and for a root mutation field every request of an earlier wave
fn direct_deps(
    p: &Plan,
    requests: &[Printed],
    fetch_owner: &[FetchAt],
    i: usize,
    at_root: bool,
) -> Vec<u32> {
    let r = &requests[i];
    let owner = |f: u32| fetch_owner[f as usize].request;
    let mut deps: Vec<u32> = Vec::new();
    for &f in r.aliases.iter().flat_map(|a| &a.fetches) {
        let x = &p.fetches[f as usize];
        for &d in std::iter::once(&x.parent).chain(&x.extra_dependencies) {
            if d == NONE || owner(d) == i as u32 {
                continue;
            }
            if !deps.contains(&owner(d)) {
                deps.push(owner(d));
            }
        }
    }
    // a mutation field starts once everything before it is done
    if at_root && p.op.mutation {
        for (j, earlier) in requests[..i].iter().enumerate() {
            if earlier.wave < r.wave && !deps.contains(&(j as u32)) {
                deps.push(j as u32);
            }
        }
    }
    deps
}

/// The fetches entity request `r` may copy from: what its dependencies (`waits_for`) fetch,
/// the same for every alias, and some fetches of earlier-wave requests. Copying from one of
/// those makes the request wait for it too, which can't make it later than its wave. A
/// @fromContext fetch's values depend on where it was asked from, so they're never copied.
fn reuse_sources(
    p: &Plan,
    requests: &[Printed],
    fetch_owner: &[FetchAt],
    r: &Printed,
    waits_for: &[bool],
) -> Vec<Source> {
    let first = &p.fetches[r.aliases[0].fetches[0] as usize];
    let mut sources: Vec<Source> = (0..p.fetches.len() as u32)
        .filter(|&f| waits_for[fetch_owner[f as usize].request as usize])
        .filter(|&f| p.fetches[f as usize].ctx.is_empty())
        .map(Source::Whole)
        .collect();
    for (j, e) in requests.iter().enumerate() {
        if waits_for[j] || e.wave >= r.wave {
            continue;
        }
        // root fetches whole, from any subgraph; entity fetches to the same subgraph right
        // below one (as the planner counts sources), only the objects at their own path: see
        // `reuse`
        for &f in e.aliases.iter().flat_map(|a| &a.fetches) {
            let x = &p.fetches[f as usize];
            if !x.ctx.is_empty() {
                continue;
            }
            if !x.is_entity() {
                sources.push(Source::Whole(f));
            } else if x.sg == first.sg && !p.fetches[x.parent as usize].is_entity() {
                sources.push(Source::OwnPath(f));
            }
        }
    }
    sources
}

/// An entity request as `entity_request` builds it
struct EntityRequest {
    aliases: Box<[Alias]>,
    /// the class of its `data`: one key per alias
    class: u32,
    ctx: Option<Box<CtxReq>>,
    /// the fetches it copies from
    used: Vec<u32>,
}

impl<'a, 's, 'o> Builder<'a, 's, 'o> {
    /// The request templates, one per printed request. `fetch_owner`: the request and alias
    /// each fetch went to. `entity_classes`: per request, the class of each alias.
    pub(super) fn requests(
        &mut self,
        requests: &[Printed],
        fetch_owner: &[FetchAt],
        entity_classes: &[Vec<u32>],
    ) -> Vec<RequestTemplate> {
        let p = self.p;
        let mut out = Vec::with_capacity(requests.len());
        // per request, the requests it waits for, directly or through others
        let mut waits_for: Vec<Vec<bool>> = Vec::with_capacity(requests.len());
        for (i, r) in requests.iter().enumerate() {
            let first = &p.fetches[r.aliases[0].fetches[0] as usize];
            let at_root = !r.entity && !first.is_nested_query;
            let mut deps = direct_deps(p, requests, fetch_owner, i, at_root);
            let mut closure = vec![false; requests.len()];
            for &d in &deps {
                merge_closure(&mut closure, d, &waits_for);
            }
            // declared ones only, as the printer listed them: `vars` starts with them, in order
            let vars: Box<[u16]> = r.vars.as_slice().into();
            let root_cells = if at_root {
                self.root_cells(r)
            } else {
                Box::default()
            };
            let (when, class, kind, ctx) = if r.entity {
                let sources = if self.reuse {
                    reuse_sources(p, requests, fetch_owner, r, &closure)
                } else {
                    Vec::new()
                };
                let entities = self.entity_request(i, r, &entity_classes[i], &sources);
                for f in entities.used {
                    let o = fetch_owner[f as usize].request;
                    if !closure[o as usize] {
                        deps.push(o);
                        merge_closure(&mut closure, o, &waits_for);
                    }
                }
                let kind = RequestKind::Entities(entities.aliases);
                (RunConditions::ALWAYS, entities.class, kind, entities.ctx)
            } else if at_root {
                let when = self.when(&r.aliases[0].fetches);
                (when, self.final_class(0), RequestKind::Root, None)
            } else {
                let when = self.when(&r.aliases[0].fetches);
                let c = self.path_class(first.path);
                let path = self.path(first.path);
                (when, self.final_class(c), RequestKind::Query(path), None)
            };
            // a request carrying fetches at several paths names none of them
            let one_path = r
                .aliases
                .iter()
                .flat_map(|a| &a.fetches)
                .all(|&f| p.fetches[f as usize].path == first.path);
            let affected_path = (!at_root && one_path).then(|| self.affected_path(first.path));
            out.push(RequestTemplate {
                affected_path,
                root_cells,
                dependents: Box::new([]),
                last_body_size: Default::default(),
                scalar_paths: Default::default(),
                sg: r.sg,
                sg_name: self.s.sg_names[r.sg as usize].into(),
                body_prefix: body_head(&r.text).into(),
                vars,
                deps: deps.into(),
                when,
                class,
                kind,
                ctx,
            });
            waits_for.push(closure);
        }
        for i in 0..out.len() {
            let dependents: Vec<u32> = (0..out.len() as u32)
                .filter(|&j| out[j as usize].deps.contains(&(i as u32)))
                .collect();
            out[i].dependents = dependents.into();
        }
        out
    }

    /// The aliases of entity request `i`, each read into its class of `alias_classes`, and
    /// their `data` class. `sources`: the fetches an alias may copy from.
    fn entity_request(
        &mut self,
        i: usize,
        r: &Printed,
        alias_classes: &[u32],
        sources: &[Source],
    ) -> EntityRequest {
        let p = self.p;
        let mut aliases = Vec::with_capacity(r.aliases.len());
        let single = r.aliases.len() == 1;
        let mut data_keys = Vec::with_capacity(r.aliases.len());
        let mut used = Vec::new();
        for (a, alias) in r.aliases.iter().enumerate() {
            let class = self.final_class(alias_classes[a]);
            let (name, var_key) = if single {
                ("_entities".to_string(), json_key(&p.reps_name()))
            } else {
                (format!("_e{a}"), json_key(&p.batch_reps_name(a)))
            };
            let reps = self.reps(&alias.fetches, class);
            let paths: Box<[Path]> = (alias.fetches.iter())
                .map(|&f| self.path(p.fetches[f as usize].path))
                .collect();
            let at = FetchAt {
                request: i as u32,
                alias: a as u32,
            };
            let reuse = self
                .reuse(at, &alias.fetches, class, &reps, sources, &mut used)
                .map(|found| {
                    self.described.extend(found.described);
                    found.reuse
                });
            data_keys.push(Key::new(&name, class, data_keys.len()));
            let ctx = self.ctx_vars(&alias.fetches);
            aliases.push(Alias {
                ctx,
                reuse,
                var_key,
                field: a as u16,
                when: self.when(&alias.fetches),
                affected: (!single && alias.fetches.len() == 1)
                    .then(|| self.affected_path(p.fetches[alias.fetches[0] as usize].path)),
                paths,
                class,
                reps: reps.into(),
                copy_shared: false,
            });
        }
        let ctx = self.ctx_req(&r.text, &aliases, &data_keys);
        let class = self.classes_out.len() as u32;
        self.classes_out.push(StoreClass {
            keys: data_keys.into(),
            typename: NO_FIELD,
            guesses: 0,
        });
        EntityRequest {
            aliases: aliases.into(),
            class,
            ctx,
            used,
        }
    }

    /// How an entity request with @fromContext values goes out, `None` without any
    #[cold]
    pub(super) fn ctx_req(
        &mut self,
        text: &str,
        aliases: &[Alias],
        data_keys: &[Key],
    ) -> Option<Box<CtxReq>> {
        if aliases.iter().all(|a| a.ctx.is_empty()) {
            return None;
        }
        let name = |k: &[u8]| String::from_utf8_lossy(&k[1..k.len() - 2]).into_owned();
        let mut grouped = Vec::new();
        let mut one_per_wave = false;
        for a in aliases {
            grouped.push(name(&a.var_key));
            for v in a.ctx.iter().flatten() {
                grouped.push(name(&v.json_key));
                one_per_wave |= v.non_null;
            }
        }
        // a text that can't be copied per wave (no template): empty parts, so one request per
        // wave (`one_per_wave` below)
        let CtxTemplate {
            shared,
            defs,
            fields,
            frags,
        } = ctx_template(text, &grouped).unwrap_or_default();
        let mut keys = Vec::with_capacity(GROUP_WAVES * aliases.len());
        for k in 0..GROUP_WAVES {
            for (a, alias) in aliases.iter().enumerate() {
                let cell = keys.len();
                keys.push(Key::new(
                    &format!("{}_{k}", data_keys[a].name()),
                    alias.class,
                    cell,
                ));
            }
        }
        let class = self.classes_out.len() as u32;
        self.classes_out.push(StoreClass {
            keys: keys.into(),
            typename: NO_FIELD,
            guesses: 0,
        });
        let mut by_type = Vec::new();
        let all: Vec<&[u8]> = aliases
            .iter()
            .flat_map(|a| a.reps.iter().flat_map(|r| r.names.iter().map(|n| &n[..])))
            .collect();
        // a subgraph that has the type as an interface object gets every entity as the
        // interface, under one `... on`: nothing to split by type
        let as_interface = aliases
            .iter()
            .any(|a| a.reps.iter().any(|r| !r.send_as.is_empty()));
        if one_per_wave && aliases.len() == 1 && all.len() > 1 && !as_interface {
            let alias = &aliases[0];
            for &ty in &all {
                let Some(text) = only_types(text, &self.p.reps_name(), ty, &all) else {
                    by_type.clear();
                    break;
                };
                let head = body_head(&text);
                let vars: Vec<u16> = alias.ctx[0]
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| uses_var(&text, &name(&v.json_key)))
                    .map(|(k, _)| k as u16)
                    .collect();
                by_type.push(TypeSplit {
                    type_name: ty.into(),
                    head: head.into(),
                    vars: vars.into(),
                });
            }
        }
        Some(Box::new(CtxReq {
            by_type: by_type.into(),
            one_per_wave: one_per_wave || fields.is_empty(),
            waves_per_request: GROUP_WAVES,
            class,
            shared: shared.into(),
            defs: defs.into(),
            fields: fields.into(),
            frags: frags.into(),
            name: None,
        }))
    }

    /// The @fromContext variables of each fetch, empty when none has any.
    pub(super) fn ctx_vars(&mut self, fetches: &[u32]) -> Box<[Box<[CtxVar]>]> {
        let p = self.p;
        if fetches
            .iter()
            .all(|&f| p.fetches[f as usize].ctx.is_empty())
        {
            return Box::default();
        }
        fetches.iter().map(|&f| self.ctx_of(f)).collect()
    }

    #[cold]
    pub(super) fn ctx_of(&mut self, f: u32) -> Box<[CtxVar]> {
        let (p, s) = (self.p, self.s);
        let x = &p.fetches[f as usize];
        let mut out = Vec::new();
        for (k, &(fd, j, anc)) in x.ctx.iter().enumerate() {
            let a = &s.ctx_args[&(fd, x.sg)][j as usize];
            let mut depth = 0u16;
            let mut n = anc;
            while n != 0 {
                depth += 1;
                n = p.paths.nodes[n as usize].0;
            }
            let class = self.path_class(anc);
            let class = self.final_class(class);
            // only an ancestor of a type that sets the context gives a value: one above can be
            // of another type, the value then comes from a farther one or is null
            let sets = s
                .ctx_of
                .get(&p.path_type(anc))
                .is_some_and(|c| c.contains(&a.ctx));
            let on = if !sets
                && class != NO_CLASS
                && self.classes_out[class as usize].typename != NO_FIELD
            {
                self.ctx_type_set(a.ctx)
            } else {
                NO_SET
            };
            let mut sources = Vec::new();
            self.ctx_sources(&a.sel, class, on, &mut Vec::new(), &mut sources);
            out.push(CtxVar {
                json_key: json_key(&p.ctx_name(f, k)),
                depth,
                sources: sources.into(),
                non_null: a.ty.ends_with('!'),
            });
        }
        out.into()
    }

    /// The steps to each leaf of a context selection, from objects of `class`.
    pub(super) fn ctx_sources(
        &mut self,
        sel: &KeySel,
        class: u32,
        on: u32,
        prefix: &mut Vec<Step>,
        out: &mut Vec<Path>,
    ) {
        let s = self.s;
        if class == NO_CLASS {
            return;
        }
        for (i, (n, sub)) in sel.fields.iter().enumerate() {
            // where the planner wrote it: under its own name, or aliased when a client field
            // took the name
            let args = sel.fargs.get(i).map_or("", |a| a.as_str());
            let key: std::borrow::Cow<str> = if !args.is_empty() || self.p.is_alias(*n) {
                self.p.added_key(*n, args).into()
            } else {
                s.names.name(*n).into()
            };
            let keys = &self.classes_out[class as usize].keys;
            let mut field = Key::cell_in(keys, &key);
            if field == NO_FIELD && key == "__typename" {
                field = self.classes_out[class as usize].typename;
            }
            if field == NO_FIELD {
                continue;
            }
            let child = keys[field as usize].child;
            prefix.push(Step { on, field });
            if sub.fields.is_empty() && sub.on.is_empty() {
                out.push(prefix.as_slice().into());
            } else {
                self.ctx_sources(sub, child, NO_SET, prefix, out);
            }
            prefix.pop();
        }
        for (t, sub) in &sel.on {
            let ty = s.type_of_name.get(t).copied().unwrap_or(NONE);
            if ty == NONE {
                continue;
            }
            let set = self.type_set(ty);
            self.ctx_sources(sub, class, set, prefix, out);
        }
    }

    /// A path program: the cells from the root to the objects at `path` (final classes).
    pub(super) fn path(&mut self, path: u32) -> Path {
        let nodes = &self.p.paths.nodes;
        let mut chain = std::mem::take(&mut self.scratch.chain);
        chain.clear();
        let mut n = path;
        while n != 0 {
            chain.push(n);
            n = nodes[n as usize].0;
        }
        let mut steps = Vec::with_capacity(chain.len());
        let mut class = self.final_class(0);
        for &n in chain.iter().rev() {
            // a node's prefix always ends at the same class, so its step is the same too
            let (step, next) = match self.scratch.path_steps[n as usize] {
                Some(x) => x,
                None => {
                    let x = self.path_step(n, class);
                    self.scratch.path_steps[n as usize] = Some(x);
                    x
                }
            };
            steps.push(step);
            class = next;
            if class == NO_CLASS {
                break;
            }
        }
        self.scratch.chain = chain;
        steps.into()
    }

    /// The step of path node `n` from objects of `class`, and the class under it
    pub(super) fn path_step(&mut self, n: u32, class: u32) -> (Step, u32) {
        let (_, key, _, on) = self.p.paths.nodes[n as usize];
        let on = if on == NONE {
            NO_SET
        } else {
            self.type_set(on)
        };
        let keys = &self.classes_out[class as usize].keys;
        let field = if (key as usize) < self.op.keys.names.len() {
            self.field_of(class, key)
        } else {
            Key::cell_in(keys, self.p.key_name(key))
        };
        let next = if field == NO_FIELD {
            NO_CLASS
        } else {
            keys[field as usize].child
        };
        (Step { on, field }, next)
    }

    /// `users.@.reviews`, a type condition as `|[T].` before its field
    pub(super) fn affected_path(&self, path: u32) -> Box<str> {
        let mut out = String::new();
        for (key, list, on) in self.p.paths.segments(path) {
            if on != NONE {
                out.push_str("|[");
                out.push_str(self.s.type_name(on));
                out.push_str("].");
            } else if !out.is_empty() {
                out.push('.');
            }
            out.push_str(self.p.key_name(key));
            for _ in 0..list {
                out.push_str(".@");
            }
        }
        out.into()
    }

    /// The representations of an alias's fetches, per type.
    pub(super) fn reps(&mut self, fetches: &[u32], class: u32) -> Vec<RepresentationTemplate> {
        let (p, s) = (self.p, self.s);
        let mut out: Vec<RepresentationTemplate> = Vec::new();
        let mut built: Vec<Vec<TypeId>> = Vec::new();
        for &f in fetches {
            let x = &p.fetches[f as usize];
            for r in &x.reps {
                let mut types: Vec<TypeId> = Vec::new();
                for &t in r.types() {
                    types.extend(s.possible_all(t));
                    types.push(t);
                }
                types.sort_unstable();
                types.dedup();
                // the first rep of a type set wins, the rest aren't built at all
                if self.objs_narrowed {
                    // split reps don't hold the whole set: remember it apart
                    if built.contains(&types) {
                        continue;
                    }
                    built.push(types.clone());
                } else if out.iter().any(|o| *o.types == *types) {
                    continue;
                }
                let mut fields = Vec::new();
                self.rep_fields(
                    &s.ty(r.ty).keys[r.key as usize].sel,
                    class,
                    false,
                    &mut fields,
                );
                for q in &r.requiring_fields {
                    let sel = &s.requires[&(*q, x.sg)];
                    self.rep_fields(sel, class, true, &mut fields);
                    self.rep_top_on(sel, &types, class, &mut fields);
                }
                let when = self.rep_when(fetches, &types);
                let send_as = if s.is_iobj(r.ty, x.sg) {
                    quoted(s.type_name(r.ty))
                } else {
                    Box::default()
                };
                let Some(groups) = self.split_by_when(fetches, &types, &when) else {
                    out.push(RepresentationTemplate {
                        names: types.iter().map(|&t| quoted(s.type_name(t))).collect(),
                        types: types.into(),
                        fields: fields.into(),
                        when,
                        send_as,
                    });
                    continue;
                };
                let fields: Box<[RepresentationField]> = fields.into();
                for (types, when) in groups {
                    out.push(RepresentationTemplate {
                        names: types.iter().map(|&t| quoted(s.type_name(t))).collect(),
                        types: types.into(),
                        fields: fields.clone(),
                        when,
                        send_as: send_as.clone(),
                    });
                }
            }
        }
        out
    }

    /// One rep per group of object types whose entities are asked for under the same
    /// conditions: an object type no switched-on part asks about isn't sent. Abstract types
    /// stay with the conditions of the whole set. `None`: one rep for all of `types`.
    pub(super) fn split_by_when(
        &mut self,
        fetches: &[u32],
        types: &[TypeId],
        when: &RunConditions,
    ) -> Option<Vec<(Vec<TypeId>, RunConditions)>> {
        if !self.objs_narrowed || when.is_always() {
            return None;
        }
        let s = self.s;
        let mut groups: Vec<(Vec<TypeId>, RunConditions)> = Vec::new();
        let mut rest = Vec::new();
        for &t in types {
            if !s.is_object(t) {
                rest.push(t);
                continue;
            }
            let w = self.obj_when(fetches, t);
            match groups.iter_mut().find(|g| g.1 == w) {
                Some(g) => g.0.push(t),
                None => groups.push((vec![t], w)),
            }
        }
        if groups.len() < 2 {
            return None;
        }
        if !rest.is_empty() {
            groups.push((rest, when.clone()));
        }
        Some(groups)
    }

    pub(super) fn rep_fields(
        &mut self,
        sel: &KeySel,
        class: u32,
        nullable: bool,
        out: &mut Vec<RepresentationField>,
    ) {
        let (p, s) = (self.p, self.s);
        for (i, (n, sub)) in sel.fields.iter().enumerate() {
            let name = s.names.name(*n);
            let args = sel.fargs.get(i).map_or("", |a| a.as_str());
            let key: std::borrow::Cow<str> = if !args.is_empty() || p.is_alias(*n) {
                p.added_key(*n, args).into()
            } else {
                name.into()
            };
            let mut field = Key::cell_in(&self.classes_out[class as usize].keys, &key);
            let mut alts: Vec<u16> = Vec::new();
            if args.is_empty() {
                for &(_, tag) in p.apart_tags.iter().filter(|x| x.0 == *n) {
                    let a = Key::cell_in(
                        &self.classes_out[class as usize].keys,
                        &p.req_alias(name, "", tag),
                    );
                    if a != NO_FIELD {
                        alts.push(a);
                    }
                }
            }
            if field == NO_FIELD && !alts.is_empty() {
                field = alts.remove(0);
            }
            let out_key = json_key(name);
            // written already (a key and a @requires under the same field): add what's new
            // below it, `f { a }` + `f { b }` sends `f { a b }`
            if let Some(i) = out.iter().position(|f| f.json_key.as_ref() == &*out_key) {
                let mut f =
                    std::mem::replace(&mut out[i], rep_field(Box::new([]), NO_FIELD, false, false));
                self.rep_below(&mut f, sub, class, nullable);
                out[i] = f;
                continue;
            }
            let typename = !sub.on.is_empty();
            let mut f = rep_field(out_key.clone(), field, typename, nullable);
            f.fallbacks = alts
                .iter()
                .map(|&a| rep_field(out_key.clone(), a, typename, nullable))
                .collect();
            self.rep_below(&mut f, sub, class, nullable);
            out.push(f);
        }
    }

    /// What `sub` asks below rep field `f` read from class `fc`: in `f`, and in each of its
    /// fallbacks as laid out under that one's key
    fn rep_below(&mut self, f: &mut RepresentationField, sub: &KeySel, fc: u32, nullable: bool) {
        let child = if f.field == NO_FIELD {
            NO_CLASS
        } else {
            self.classes_out[fc as usize].keys[f.field as usize].child
        };
        if child != NO_CLASS && (!sub.fields.is_empty() || !sub.on.is_empty()) {
            let mut fields = std::mem::take(&mut f.fields).into_vec();
            self.rep_fields(sub, child, nullable, &mut fields);
            f.fields = fields.into();
            if !sub.on.is_empty() {
                let mut on = std::mem::take(&mut f.on).into_vec();
                self.rep_on(sub, None, child, nullable, &mut on);
                f.on = on.into();
                f.typename = true;
            }
        }
        let mut fallbacks = std::mem::take(&mut f.fallbacks).into_vec();
        for a in &mut fallbacks {
            self.rep_below(a, sub, fc, nullable);
        }
        f.fallbacks = fallbacks.into();
    }

    /// The top-level `... on T` parts of a @requires `sel`, for a representation of `types`:
    /// a part that applies to all of them adds its fields right in (`... on Product { price }`).
    pub(super) fn rep_top_on(
        &mut self,
        sel: &KeySel,
        types: &[TypeId],
        class: u32,
        fields: &mut Vec<RepresentationField>,
    ) {
        let s = self.s;
        for (t, osub) in &sel.on {
            let Some(&ty) = s.type_of_name.get(t) else {
                continue;
            };
            // Only include fields common to every type in this representation.
            if !types
                .iter()
                .all(|&o| o == ty || s.possible_all(ty).contains(&o))
            {
                continue;
            }
            self.rep_fields(osub, class, true, fields);
            self.rep_top_on(osub, types, class, fields);
        }
    }

    /// The `... on T` parts of `sel`, nested ones flattened: `... on A { ... on B { x } }`
    /// writes `x` for types both in A and B. `within`: the types the parent parts allow.
    pub(super) fn rep_on(
        &mut self,
        sel: &KeySel,
        within: Option<&[TypeId]>,
        class: u32,
        nullable: bool,
        on: &mut Vec<OnType>,
    ) {
        let s = self.s;
        for (t, osub) in &sel.on {
            // a type the schema doesn't know has no objects to write for
            let Some(&ty) = s.type_of_name.get(t) else {
                continue;
            };
            let mut types = s.possible_all(ty).to_vec();
            types.push(ty);
            if let Some(w) = within {
                types.retain(|t| w.binary_search(t).is_ok());
            }
            types.sort_unstable();
            let mut of = Vec::new();
            self.rep_fields(osub, class, nullable, &mut of);
            if !osub.on.is_empty() {
                self.rep_on(osub, Some(&types), class, nullable, on);
            }
            on.push(OnType {
                types: types.into(),
                fields: of.into(),
            });
        }
    }
}

/// Sets `Alias::copy_shared`. With `@fromContext` anywhere every alias copies. Otherwise an
/// alias copies when the same spot under two of its paths gets written by different aliases
/// (or nested root queries): `a.profile` by one, `b.profile` by another. They can put different
/// values under one response key, and an entity both `a` and `b` got would share `profile`.
/// When each writer writes under all of them, every place gets the same, no copy needed.
pub(super) fn mark_copy_shared(out: &mut [RequestTemplate], has_ctx: bool) {
    // only the cells count here, type filters aside: paths with the same cells get the same
    // writers, so each is kept once
    let cells = |path: &Path| -> Vec<u16> { path.iter().map(|s| s.field).collect() };
    let mut writers: Vec<PathWriter> = Vec::new();
    if !has_ctx {
        for (j, r) in out.iter().enumerate() {
            let request = j as u32;
            match &r.kind {
                RequestKind::Root => {}
                RequestKind::Query(path) => writers.push(PathWriter {
                    writer: Writer {
                        request,
                        alias: None,
                    },
                    cells: cells(path),
                }),
                RequestKind::Entities(aliases) => {
                    for (a, alias) in aliases.iter().enumerate() {
                        for path in alias.paths.iter() {
                            writers.push(PathWriter {
                                writer: Writer {
                                    request,
                                    alias: Some(a as u32),
                                },
                                cells: cells(path),
                            });
                        }
                    }
                }
            }
        }
        writers.sort_unstable();
        writers.dedup();
    }
    for (i, r) in out.iter_mut().enumerate() {
        let RequestKind::Entities(aliases) = &mut r.kind else {
            continue;
        };
        for (a, alias) in aliases.iter_mut().enumerate() {
            alias.copy_shared = has_ctx || {
                let mut paths: Vec<Vec<u16>> = alias.paths.iter().map(cells).collect();
                paths.sort_unstable();
                paths.dedup();
                let me = Writer {
                    request: i as u32,
                    alias: Some(a as u32),
                };
                shared_spot(&writers, me, &paths)
            };
        }
    }
}

/// `closure` plus request `d` and everything `d` waits for
fn merge_closure(closure: &mut [bool], d: u32, closures: &[Vec<bool>]) {
    closure[d as usize] = true;
    if let Some(c) = closures.get(d as usize) {
        for (j, &on) in c.iter().enumerate() {
            closure[j] |= on;
        }
    }
}

/// A request that writes into the store at some path: a nested root query, or an alias of
/// an entity request
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Writer {
    request: u32,
    /// `None` for a nested root query
    alias: Option<u32>,
}

/// A writer and the cells of a path it writes at
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct PathWriter {
    writer: Writer,
    cells: Vec<u16>,
}

/// A writer reaching a spot below one of the paths `shared_spot` looks at
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct WriterBelow<'c> {
    /// the spot: the cells below the path
    spot: &'c [u16],
    /// which path it's under
    path: usize,
    writer: Writer,
}

/// Some writer other than `me` reaches a spot below one path of `paths` but not the same spot
/// below another path that's written too. Paths and writers as cells.
fn shared_spot(writers: &[PathWriter], me: Writer, paths: &[Vec<u16>]) -> bool {
    if paths.len() < 2 {
        return false;
    }
    // sorted so each spot's writers per path sit together
    let mut below: Vec<WriterBelow> = Vec::new();
    for w in writers {
        if w.writer == me {
            continue;
        }
        for (k, p) in paths.iter().enumerate() {
            if w.cells.len() > p.len() && w.cells.starts_with(p) {
                below.push(WriterBelow {
                    spot: &w.cells[p.len()..],
                    path: k,
                    writer: w.writer,
                });
            }
        }
    }
    below.sort_unstable();
    below.dedup();
    // per spot: the first path's writers, every other path written there has the same ones
    below.chunk_by(|x, y| x.spot == y.spot).any(|spot| {
        let mut per_path = spot.chunk_by(|x, y| x.path == y.path);
        let first: Vec<Writer> = per_path
            .next()
            .expect("a chunk isn't empty")
            .iter()
            .map(|x| x.writer)
            .collect();
        per_path.any(|w| !w.iter().map(|x| x.writer).eq(first.iter().copied()))
    })
}

/// A rep field read from cell `field`, nothing below it yet
fn rep_field(
    json_key: Box<[u8]>,
    field: u16,
    typename: bool,
    nullable: bool,
) -> RepresentationField {
    RepresentationField {
        json_key,
        field,
        fallbacks: Box::new([]),
        fields: Box::new([]),
        on: Box::new([]),
        typename,
        nullable,
    }
}
