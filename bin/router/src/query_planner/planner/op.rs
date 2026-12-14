// The operation in the planner's flat tables, built from the parsed document (`doc`): the query
// as written, no inlining.

use super::doc::{self, Def, Doc, OpKind};
use super::lex::{FxMap, Interner};
use super::schema::{Schema, TypeId, NONE};

#[derive(Clone, Copy, Debug)]
pub enum Sel {
    Field(u32),
    Inline(u32),
    Spread(u32),
}

pub type Span = (u32, u32);

pub struct Field {
    /// schema name id (NONE if the schema doesn't know the name)
    pub name: u32,
    /// response key, op-local id
    pub key: u32,
    pub alias: Option<Span>,
    pub name_span: Span,
    pub args: Span,
    pub dirs: Span,
    pub set: u32,
    /// same id = same alias, name, arguments and directives (as written)
    pub field_signature: u32,
    /// same id = same field including its whole sub-selection (as written)
    pub subtree_signature: u32,
}

pub struct Inline {
    pub cond: Option<Span>,
    pub dirs: Span,
    pub set: u32,
}

pub struct Spread {
    pub frag: u32,
    pub dirs: Span,
}

pub struct Frag {
    pub name: Span,
    pub cond: Span,
    pub set: u32,
}

pub struct Op<'a> {
    pub src: &'a str,
    pub mutation: bool,
    pub subscription: bool,
    pub keys: Interner<'a>,
    pub sigs: Interner<'a>,
    /// content id per selection set (hash-consed)
    pub set_sig: Vec<u32>,
    pub root: u32,
    pub sets: Vec<(u32, u32)>,
    pub items: Vec<Sel>,
    pub fields: Vec<Field>,
    pub inlines: Vec<Inline>,
    pub spreads: Vec<Spread>,
    pub frags: Vec<Frag>,
    /// (variable name, definition text)
    pub vars: Vec<(Span, Span)>,
    /// Written fields the request may not see, see `mask_fields`: the planner leaves them
    /// out, the client gets them as null. Empty when there are none.
    pub masked: Vec<bool>,
}

impl<'a> Op<'a> {
    pub fn text(&self, s: Span) -> &'a str {
        &self.src[s.0 as usize..s.1 as usize]
    }
    pub fn set(&self, set: u32) -> &[Sel] {
        if set == NONE {
            return &[];
        }
        let (a, b) = self.sets[set as usize];
        &self.items[a as usize..b as usize]
    }
    pub fn masked(&self, fid: u32) -> bool {
        self.masked.get(fid as usize).copied().unwrap_or(false)
    }
    /// How many fields are written in the source (fragment bodies once).
    pub fn written_fields(&self) -> usize {
        self.fields.len()
    }
}

pub fn parse<'a>(src: &'a str, schema: &Schema) -> Result<Op<'a>, String> {
    parse_named(src, schema, None)
}

/// `parse`, for a document with several operations: the one called `name`, the others skipped
pub fn parse_named<'a>(
    src: &'a str,
    schema: &Schema,
    name: Option<&str>,
) -> Result<Op<'a>, String> {
    Ok(from_doc(
        &doc::parse(src).map_err(|e| e.to_string())?,
        schema,
        name,
    )?)
}

/// Why a parsed document has no operation for the planner. Validation rules all of these out,
/// so the router only sees them when a plugin skipped it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpError {
    UnknownFragment(String),
    /// Several operations called `name` (or several and no name)
    SeveralOperations(Option<String>),
    NoOperation,
}

impl OpError {
    /// The validation rule that catches it
    pub fn rule(&self) -> &'static str {
        match self {
            OpError::UnknownFragment(_) => "KnownFragmentNames",
            OpError::SeveralOperations(Some(_)) => "UniqueOperationNames",
            OpError::SeveralOperations(None) => "LoneAnonymousOperation",
            OpError::NoOperation => "ExecutableDefinitions",
        }
    }
}

impl std::fmt::Display for OpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpError::UnknownFragment(name) => write!(f, "Unknown fragment \"{name}\"."),
            OpError::SeveralOperations(Some(name)) => {
                write!(f, "There can be only one operation named \"{name}\".")
            }
            OpError::SeveralOperations(None) => {
                f.write_str("This anonymous operation must be the only defined operation.")
            }
            OpError::NoOperation => {
                f.write_str("An operation was expected, but none were present.")
            }
        }
    }
}

impl From<OpError> for String {
    fn from(e: OpError) -> String {
        e.to_string()
    }
}

/// The operation called `name` (the only one, without a name) of a parsed document, in the
/// planner's tables
pub fn from_doc<'a>(doc: &Doc<'a>, schema: &Schema, name: Option<&str>) -> Result<Op<'a>, OpError> {
    let src = doc.src;
    let mut op = Op {
        src,
        mutation: false,
        subscription: false,
        keys: Interner::default(),
        sigs: Interner::default(),
        set_sig: Vec::new(),
        root: NONE,
        sets: Vec::new(),
        items: Vec::new(),
        fields: Vec::new(),
        inlines: Vec::new(),
        spreads: Vec::new(),
        frags: Vec::new(),
        vars: Vec::new(),
        masked: Vec::new(),
    };
    let mut b = Build {
        schema,
        doc,
        stack: Vec::new(),
        cons: FxMap::default(),
        small: FxMap::default(),
        spread_names: Vec::new(),
    };
    for &def in &doc.defs {
        let o = match def {
            Def::Frag(i) => {
                let f = &doc.frags[i as usize];
                let set = b.set(f.set, &mut op);
                op.frags.push(Frag {
                    name: span_of(src, f.name),
                    cond: span_of(src, f.cond),
                    set,
                });
                continue;
            }
            Def::Op(i) => &doc.ops[i as usize],
        };
        if name.is_some() && o.name != name {
            continue;
        }
        if op.root != NONE {
            return Err(OpError::SeveralOperations(name.map(str::to_string)));
        }
        op.mutation = o.kind == OpKind::Mutation;
        op.subscription = o.kind == OpKind::Subscription;
        op.vars.extend(
            doc.vars(o.vars)
                .iter()
                .map(|v| (span_of(src, v.name), v.span)),
        );
        op.root = b.set(o.set, &mut op);
    }
    for (i, name) in b.spread_names.iter().enumerate() {
        let f = doc
            .frags
            .iter()
            .position(|f| f.name == *name)
            .ok_or_else(|| OpError::UnknownFragment(name.to_string()))?;
        op.spreads[i].frag = f as u32;
    }
    if op.root == NONE {
        return Err(OpError::NoOperation);
    }
    Ok(op)
}

/// Where `s`, a slice of `src`, sits in it
fn span_of(src: &str, s: &str) -> Span {
    let at = (s.as_ptr() as usize - src.as_ptr() as usize) as u32;
    (at, at + s.len() as u32)
}

struct Build<'s, 'd, 'a> {
    schema: &'s Schema<'s>,
    doc: &'d Doc<'a>,
    stack: Vec<(Sel, u64)>,
    cons: FxMap<Vec<u64>, u32>,
    /// `cons` for fields and inline fragments, keyed without an allocation. Ids are shared
    /// with `cons`.
    small: FxMap<[u64; 3], u32>,
    spread_names: Vec<&'a str>,
}

impl<'a> Build<'_, '_, 'a> {
    fn set(&mut self, r: doc::Range, op: &mut Op<'a>) -> u32 {
        let mark = self.stack.len();
        for &sel in self.doc.set(r) {
            let sel = self.selection(sel, op);
            let dirs = match sel.0 {
                Sel::Field(i) => op.fields[i as usize].dirs,
                Sel::Inline(i) => op.inlines[i as usize].dirs,
                Sel::Spread(i) => op.spreads[i as usize].dirs,
            };
            if dirs.0 != dirs.1 && never(op.text(dirs)) {
                continue; // `@skip(if: true)` / `@include(if: false)`: not there at all
            }
            self.stack.push(sel);
        }
        let start = op.items.len() as u32;
        let codes: Vec<u64> = self.stack[mark..].iter().map(|x| x.1).collect();
        op.items.extend(self.stack.drain(mark..).map(|x| x.0));
        op.sets.push((start, op.items.len() as u32));
        let sig = self.cons(codes);
        op.set_sig.push(sig);
        op.sets.len() as u32 - 1
    }

    fn cons(&mut self, v: Vec<u64>) -> u32 {
        let n = (self.cons.len() + self.small.len()) as u32;
        *self.cons.entry(v).or_insert(n)
    }

    fn cons3(&mut self, k: [u64; 3]) -> u32 {
        let n = (self.cons.len() + self.small.len()) as u32;
        *self.small.entry(k).or_insert(n)
    }

    fn selection(&mut self, sel: doc::Sel, op: &mut Op<'a>) -> (Sel, u64) {
        let src = op.src;
        match sel {
            doc::Sel::Spread(i) => {
                let s = &self.doc.spreads[i as usize];
                let name = span_of(src, s.name);
                let dirs = s.dirs_span;
                let end = if dirs.0 == dirs.1 { name.1 } else { dirs.1 };
                let code = 3 << 60 | op.sigs.intern(&src[name.0 as usize..end as usize]) as u64;
                self.spread_names.push(s.name);
                op.spreads.push(Spread { frag: NONE, dirs });
                (Sel::Spread(op.spreads.len() as u32 - 1), code)
            }
            doc::Sel::Inline(i) => {
                let inl = &self.doc.inlines[i as usize];
                let cond = inl.cond.map(|c| span_of(src, c));
                let dirs = inl.dirs_span;
                let set = self.set(inl.set, op);
                let c = op.sigs.intern(inl.cond.unwrap_or("")) as u64;
                let d = op.sigs.intern(op.text(dirs)) as u64;
                let code = 2 << 60 | self.cons3([c, d, op.set_sig[set as usize] as u64]) as u64;
                op.inlines.push(Inline { cond, dirs, set });
                (Sel::Inline(op.inlines.len() as u32 - 1), code)
            }
            doc::Sel::Field(i) => self.field(i, op),
        }
    }

    fn field(&mut self, i: u32, op: &mut Op<'a>) -> (Sel, u64) {
        let src = op.src;
        let f = &self.doc.fields[i as usize];
        let name_span = span_of(src, f.name);
        let alias = f.alias.map(|a| span_of(src, a));
        let first = alias.unwrap_or(name_span);
        let (args, dirs) = (f.args_span, f.dirs_span);
        // a field always has a selection set range when it has a sub-selection, never (0, 0)
        let set = if f.set == (0, 0) {
            NONE
        } else {
            self.set(f.set, op)
        };
        let key = op.keys.intern(f.alias.unwrap_or(f.name));
        let end = [name_span, args, dirs]
            .iter()
            .filter(|s| s.0 != s.1)
            .map(|s| s.1)
            .max()
            .unwrap_or(name_span.1);
        let sig = op.sigs.intern(&src[first.0 as usize..end as usize]);
        let name = self.schema.names.get(f.name).unwrap_or(NONE);
        let sub = if set == NONE {
            u64::MAX
        } else {
            op.set_sig[set as usize] as u64
        };
        // the tag keeps a field's key apart from an inline fragment's
        let full = self.cons3([1 << 60 | sig as u64, sub, 0]);
        op.fields.push(Field {
            name,
            key,
            alias,
            name_span,
            args,
            dirs,
            set,
            field_signature: sig,
            subtree_signature: full,
        });
        (
            Sel::Field(op.fields.len() as u32 - 1),
            1 << 60 | full as u64,
        )
    }
}

/// Directives that leave the selection out whatever the variables.
fn never(dirs: &str) -> bool {
    let bare: String = dirs
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ',')
        .collect();
    if bare.contains("@skip(if:true)") || bare.contains("@include(if:false)") {
        return true;
    }
    // `@include(if: $x) @skip(if: $x)`: off either way
    bare.split("@include(if:$").skip(1).any(|r| {
        let v = r.split(')').next().unwrap_or("");
        bare.contains(&format!("@skip(if:${v})"))
    })
}

/// The written fields of `op` a request may not see, for `Op::masked`. `denied(type, None)`
/// says a type is denied, `denied(type, Some(field))` a field on it. A field is out when its
/// parent type, the field or its own type is denied, or when nothing under it is left; so is
/// everything under a fragment on a denied type. A field that's out at one place and in at
/// another (a fragment spread in two places) stays in: the writer nulls it where it's out.
pub fn mask_fields(schema: &Schema, op: &Op, denied: Denied) -> Vec<bool> {
    let mut m = Mask {
        schema,
        op,
        denied,
        out: vec![false; op.fields.len()],
        kept: vec![false; op.fields.len()],
    };
    let root = if op.mutation {
        schema.mutation
    } else if op.subscription {
        schema.subscription
    } else {
        schema.query
    };
    m.set(op.root, root, false);
    m.out.iter().zip(&m.kept).map(|(&o, &k)| o && !k).collect()
}

/// Adds the written fields `rejected` (indexes into `doc`'s field table, `op` built from `doc`)
/// to `op.masked`. A field and its `op` twin sit at the same place in the text.
pub fn mask_written(op: &mut Op, doc: &Doc, rejected: &[u32]) {
    let at: FxMap<u32, u32> = (0..op.fields.len() as u32)
        .map(|fid| (op.fields[fid as usize].name_span.0, fid))
        .collect();
    op.masked.resize(op.fields.len(), false);
    for &i in rejected {
        let Some(field) = doc.fields.get(i as usize) else {
            continue;
        };
        if let Some(&fid) = at.get(&span_of(op.src, field.name).0) {
            op.masked[fid as usize] = true;
        }
    }
}

/// Whether a type (`None`) or a field on it is denied, see `mask_fields`
pub type Denied<'a> = &'a dyn Fn(&str, Option<&str>) -> bool;

struct Mask<'a, 'o> {
    schema: &'a Schema<'a>,
    op: &'a Op<'o>,
    denied: Denied<'a>,
    out: Vec<bool>,
    kept: Vec<bool>,
}

impl Mask<'_, '_> {
    /// Whether anything of `set` (on type `ty`) is left; `all_out` when a fragment above was
    /// denied
    fn set(&mut self, set: u32, ty: TypeId, all_out: bool) -> bool {
        let (s, op) = (self.schema, self.op);
        let mut left = false;
        for &sel in op.set(set) {
            let (cond, inner) = match sel {
                Sel::Field(fid) => {
                    left |= self.field(fid, ty, all_out);
                    continue;
                }
                Sel::Inline(i) => {
                    let inl = &op.inlines[i as usize];
                    (inl.cond, inl.set)
                }
                Sel::Spread(sid) => {
                    let fr = &op.frags[op.spreads[sid as usize].frag as usize];
                    (Some(fr.cond), fr.set)
                }
            };
            let on = cond.and_then(|c| s.type_by_name(op.text(c))).unwrap_or(ty);
            let out = all_out || (self.denied)(s.type_name(on), None);
            left |= self.set(inner, on, out);
        }
        left
    }

    /// Whether field `fid` on `ty` is left
    fn field(&mut self, fid: u32, ty: TypeId, all_out: bool) -> bool {
        let (s, op) = (self.schema, self.op);
        let f = &op.fields[fid as usize];
        let parent = s.type_name(ty);
        let ret = s.field(ty, f.name).map(|fd| s.fields[fd as usize].ret);
        let mut out = all_out
            || (self.denied)(parent, None)
            || (self.denied)(parent, Some(op.text(f.name_span)))
            || ret.is_some_and(|r| (self.denied)(s.type_name(r), None));
        if let (false, Some(r)) = (out, ret) {
            out = f.set != NONE && !self.set(f.set, r, false);
        }
        if out {
            self.out[fid as usize] = true;
        } else {
            self.kept[fid as usize] = true;
        }
        !out
    }
}
