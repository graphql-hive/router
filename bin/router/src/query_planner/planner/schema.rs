// Supergraph loader: reads only the join__ bits we need into flat tables.

use super::lex::{FxMap, Interner, Lex, Tk};

pub type SubgraphId = u16;
pub type TypeId = u32;
/// A field's response shape: (named type, non-null levels, list depth)
pub type Shape = (TypeId, u16, u8);
pub const NONE: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Object,
    Interface,
    Union,
    Other,
}

/// Parsed key field set, e.g. `id org { id }`.
#[derive(Clone, Debug, Default)]
pub struct KeySel {
    pub fields: Vec<(u32, KeySel)>,
    /// arguments of each field, as written with the parentheses ("" for none)
    pub fargs: Vec<String>,
    /// `... on T { }` parts, by type name id
    pub on: Vec<(u32, KeySel)>,
    /// some field in here (at any depth) has arguments
    pub args: bool,
}

impl KeySel {
    /// Has type conditions or arguments (at any depth): the planner only
    /// knows how to fetch plain field sets
    pub fn plain(&self) -> bool {
        !self.args && self.on.is_empty() && self.fields.iter().all(|(_, s)| s.plain())
    }

    /// No fields and no `... on` parts: a leaf
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.on.is_empty()
    }

    /// Fields in it, nested ones and `... on` parts included.
    fn size(&self) -> usize {
        self.fields
            .iter()
            .chain(&self.on)
            .map(|(_, s)| 1 + s.size())
            .sum()
    }
}

pub struct Key {
    pub sg: SubgraphId,
    pub resolvable: bool,
    pub sel: KeySel,
}

pub struct TypeDef {
    pub name: u32,
    pub kind: Kind,
    pub sgs: Vec<SubgraphId>,
    pub keys: Vec<Key>,
    /// (object type, subgraph) pairs, sorted. Only for interfaces/unions.
    pub possible: Vec<(TypeId, SubgraphId)>,
    /// subgraphs that see this interface as an object type (@interfaceObject)
    pub iobj: Vec<SubgraphId>,
    /// `@inaccessible`: clients never see an object of this type
    pub hidden: bool,
}

pub const F_LIST: u8 = 1;
pub const F_REQUIRES: u8 = 2;
pub const F_PROVIDES: u8 = 4;
/// On an interface's field: every object type it can be has the field with the same type, list
/// shape and nullability
pub const F_SAME: u8 = 8;
/// `FieldDef::marks`: typed unlike a sibling object's field of that name (`field_apart`), or by
/// some subgraph unlike in the supergraph (`sg_typed`). No other field ever needs an alias
const M_APART: u8 = 1;
/// `FieldDef::marks`: some subgraph has it in `sg_typed`
const M_SG_TYPED: u8 = 2;
/// `FieldDef::marks`: some subgraph has it in `sg_typed`, and another field of the same name with
/// another shape
const M_SG_TYPED_APART: u8 = 4;
/// `FieldDef::marks`: who owns it depends on progressive override labels, see `field_labels`
const M_LABELLED: u8 = 8;
/// The high bits of a field's flags: how many lists deep its type is.
pub const LIST_SHIFT: u8 = 4;

/// An argument whose value comes from the nearest ancestor that sets `ctx`.
pub struct CtxArg<'a> {
    pub ctx: u32,
    pub name: &'a str,
    pub ty: &'a str,
    pub sel: KeySel,
}

pub struct FieldDef {
    pub name: u32,
    pub ret: TypeId,
    pub own_start: u32,
    pub own_len: u32,
    pub flags: u8,
    /// `M_*`
    marks: u8,
    /// bit `i` set: level `i` of the type is non-null, 0 the outermost (the field
    /// itself), the list depth the innermost (the items)
    pub non_null: u16,
}

impl FieldDef {
    /// How many lists the field's type is nested in
    pub fn list_depth(&self) -> u8 {
        self.flags >> LIST_SHIFT
    }
}

pub struct Schema<'a> {
    pub names: Interner<'a>,
    pub types: Vec<TypeDef>,
    pub type_of_name: FxMap<u32, TypeId>,
    pub fields: Vec<FieldDef>,
    pub field_map: FxMap<(TypeId, u32), u32>,
    pub owners: Vec<SubgraphId>,
    /// (field, subgraph) -> parsed @requires field set
    pub requires: FxMap<(u32, SubgraphId), KeySel>,
    /// (field, subgraph) -> parsed @provides field set
    pub provides: FxMap<(u32, SubgraphId), KeySel>,
    /// (field, subgraph) where the subgraph's type for the field differs -> its
    /// non-null levels and list depth there
    pub sg_typed: FxMap<(u32, SubgraphId), (u16, u8)>,
    /// (field, subgraph) -> the named type the subgraph returns, where it isn't the
    /// supergraph's (`media: [Book]` in a subgraph, `[Media]` in the supergraph)
    pub sg_ret: FxMap<(u32, SubgraphId), TypeId>,
    pub sg_names: Vec<&'a str>,
    /// interfaces that are an interface object in some subgraph
    pub iobjs: Vec<TypeId>,
    /// unions with members some of their subgraphs don't have, sorted
    pub partial_unions: Vec<TypeId>,
    /// interfaces nothing implements that are an interface object somewhere, sorted, see
    /// `written_types`
    lone_iobjs: Vec<TypeId>,
    pub query: TypeId,
    pub mutation: TypeId,
    pub subscription: TypeId,
    pub typename: u32,
    /// some name here looks like one of our generated aliases, see `push_req_alias`
    pub names_like_ours: bool,
    /// (field, its arguments as written) for the fields that have any, sorted
    args: Vec<(u32, &'a str)>,
    /// (field, subgraph) -> its @fromContext arguments
    pub ctx_args: FxMap<(u32, SubgraphId), Vec<CtxArg<'a>>>,
    /// type -> names of the contexts it sets (interned)
    pub ctx_of: FxMap<TypeId, Vec<u32>>,
    /// enum type -> its values
    pub enums: FxMap<TypeId, Vec<&'a str>>,
    /// the object types each type can be, see `possible_all`
    objects: Vec<Box<[TypeId]>>,
    /// bit per field name: object types of one interface or union type it differently
    /// (`Int!` here, `Int` there), see `typed_apart`
    typed_apart: Vec<u64>,
    /// where the planner may add each name, built the first time an operation asks (`may_add`), schema loads pay nothing for it
    added: std::sync::OnceLock<Added>,
    /// bit per field: typed unlike the first sibling object's field of that name, see
    /// `field_apart`
    field_apart: Vec<u64>,
    /// bit per interface and subgraph (`is_partial`): what's selected on the interface can't
    /// always go under `... on` it in that subgraph, see `mark_partial`
    partial: Vec<u64>,
    /// every progressive override label the supergraph has, sorted
    pub override_labels: Vec<&'a str>,
    /// labelled field -> its labels (bit `i`: label `i` of `override_labels`)
    field_labels: FxMap<u32, u64>,
    /// labelled fields with `@fromContext` arguments in some subgraph, also when it doesn't own
    /// them with these labels, see `ask_reader_labels`
    labelled_readers: Vec<u32>,
    /// labelled fields and their `@requires` as written, same
    labelled_requires: Vec<(u32, &'a str)>,
    /// `query_planner.experimental_abstract_type_folding`, see `print`'s `fold`
    pub fold: bool,
}

thread_local! {
    /// The labels asked about so far, `None` when nobody records them, see `asked_labels`
    static ASKED: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Runs `plan`, and tells which labels (as bits, see `Schema::override_labels`) it asked about:
/// those of every field it looked up the owners of, and what `Schema::ask_reader_labels` finds.
/// Nothing else in a schema depends on labels, so with the same ones of these on, `plan` gives
/// the same.
pub fn asked_labels<R>(plan: impl FnOnce() -> R) -> (R, u64) {
    /// Puts back what was there, also when `plan` panics
    struct Restore(Option<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            ASKED.set(self.0);
        }
    }
    let _restore = Restore(ASKED.replace(Some(0)));
    let planned = plan();
    (planned, ASKED.get().unwrap_or_default())
}

impl<'a> Schema<'a> {
    pub fn field(&self, ty: TypeId, name: u32) -> Option<u32> {
        self.field_map.get(&(ty, name)).copied()
    }
    pub fn owners(&self, f: u32) -> &[SubgraphId] {
        let fd = &self.fields[f as usize];
        if fd.marks & M_LABELLED != 0 {
            self.ask_labels(f);
        }
        &self.owners[fd.own_start as usize..(fd.own_start + fd.own_len) as usize]
    }
    /// Someone asks who owns `f`, a field with labels, see `asked_labels`
    #[cold]
    #[inline(never)]
    fn ask_labels(&self, f: u32) {
        ASKED.with(|asked| {
            if let Some(labels) = asked.get() {
                let own = self.field_labels.get(&f).copied().unwrap_or_default();
                asked.set(Some(labels | own));
            }
        });
    }
    /// Fields with `@fromContext` arguments are found by their name in the operation, or in a
    /// `@requires` of a field it names (see `plan::context`), with no look at who owns them.
    /// This asks about the labels that decide if they have any.
    #[cold]
    pub fn ask_reader_labels(&self, op: &super::op::Op) {
        if self.labelled_readers.is_empty() || ASKED.get().is_none() {
            return;
        }
        let name = |f: u32| self.fields[f as usize].name;
        let in_op = |f: u32| op.fields.iter().any(|x| x.name == name(f));
        let mut required: Vec<u32> = Vec::new();
        for (&(f, _), sel) in &self.requires {
            if in_op(f) {
                super::plan::key_sel_names(sel, &mut required);
            }
        }
        // the ones of a label that's off aren't in `requires`
        for &(_, set) in self.labelled_requires.iter().filter(|r| in_op(r.0)) {
            let words = set.split(|c: char| c != '_' && !c.is_ascii_alphanumeric());
            required.extend(words.filter_map(|word| self.names.get(word)));
        }
        for &f in &self.labelled_readers {
            if in_op(f) || required.contains(&name(f)) {
                self.ask_labels(f);
            }
        }
    }
    pub fn owns(&self, f: u32, sg: SubgraphId) -> bool {
        self.owners(f).contains(&sg)
    }
    /// `f`'s arguments as written, empty when it has none
    pub fn args(&self, f: u32) -> &'a str {
        let at = self.args.binary_search_by_key(&f, |a| a.0);
        at.map_or("", |i| self.args[i].1)
    }
    /// Does field `f` have a `@requires` in subgraph `sg`?
    pub fn has_req(&self, f: u32, sg: SubgraphId) -> bool {
        self.fields[f as usize].flags & F_REQUIRES != 0 && self.requires.contains_key(&(f, sg))
    }
    /// Is there something on interface `t` that can't go under `... on t` in subgraph `sg`?
    #[inline]
    pub fn is_partial(&self, t: TypeId, sg: SubgraphId) -> bool {
        bit(&self.partial, self.type_in(t, sg))
    }
    fn type_in(&self, t: TypeId, sg: SubgraphId) -> u32 {
        t * self.sg_names.len() as u32 + sg as u32
    }
    /// Is field `f` typed unlike another it could end up next to, in the supergraph or a subgraph?
    #[inline]
    pub fn apart(&self, f: u32) -> bool {
        self.fields[f as usize].marks & M_APART != 0
    }
    /// Can field `f` need an alias for the way a subgraph types it, next to a field of the same
    /// name?
    #[inline]
    pub fn sg_typed_apart(&self, f: u32) -> bool {
        self.fields[f as usize].marks & M_SG_TYPED_APART != 0
    }
    /// Is field `f` in `sg_typed` for some subgraph?
    #[inline]
    pub fn sg_typed_any(&self, f: u32) -> bool {
        self.fields[f as usize].marks & M_SG_TYPED != 0
    }
    /// `shape_in`, the type only for a leaf: two of these can share a response key when they're
    /// the same
    pub fn leaf_shape_in(&self, f: u32, sg: SubgraphId) -> Shape {
        let (ret, null, depth) = self.shape_in(f, sg);
        let leaf = !self.is_object(ret) && !self.is_abstract(ret);
        (if leaf { ret } else { NONE }, null, depth)
    }
    /// `f`'s response shape in subgraph `sg`: (named type, non-null levels, list depth)
    pub fn shape_in(&self, f: u32, sg: SubgraphId) -> Shape {
        let x = &self.fields[f as usize];
        match self.sg_typed.get(&(f, sg)) {
            Some(&(nn, depth)) => (
                self.sg_ret.get(&(f, sg)).copied().unwrap_or(x.ret),
                nn,
                depth,
            ),
            None => (x.ret, x.non_null, x.list_depth()),
        }
    }
    pub fn ty(&self, t: TypeId) -> &TypeDef {
        &self.types[t as usize]
    }
    pub fn is_object(&self, t: TypeId) -> bool {
        self.types[t as usize].kind == Kind::Object
    }
    /// `t` when it's an object type, else `NONE`
    pub fn object_or_none(&self, t: TypeId) -> TypeId {
        if self.is_object(t) {
            t
        } else {
            NONE
        }
    }
    pub fn is_abstract(&self, t: TypeId) -> bool {
        matches!(self.types[t as usize].kind, Kind::Interface | Kind::Union)
    }
    /// Is `t` an interface object in `sg` (an object there, an interface elsewhere)?
    pub fn is_iobj(&self, t: TypeId, sg: SubgraphId) -> bool {
        self.types[t as usize].iobj.contains(&sg)
    }
    pub fn in_sg(&self, t: TypeId, sg: SubgraphId) -> bool {
        self.types[t as usize].sgs.contains(&sg)
    }
    pub fn type_name(&self, t: TypeId) -> &'a str {
        self.names.name(self.types[t as usize].name)
    }
    pub fn type_by_name(&self, name: &str) -> Option<TypeId> {
        self.type_of_name.get(&self.names.get(name)?).copied()
    }
    /// Object types of an abstract type that subgraph `sg` can return.
    pub fn possible_in(&self, t: TypeId, sg: SubgraphId, out: &mut Vec<TypeId>) {
        out.clear();
        for &(o, s) in &self.types[t as usize].possible {
            if s == sg && self.is_object(o) {
                out.push(o);
            }
        }
    }
    /// The object types `t` can be, in any subgraph: itself for an object type
    pub fn possible_all(&self, t: TypeId) -> &[TypeId] {
        &self.objects[t as usize]
    }

    /// Is every object of type `b` an `a` too? NONE: any object
    pub fn covers(&self, a: TypeId, b: TypeId) -> bool {
        let is_a = |o: &TypeId| *o == a || self.possible_all(a).binary_search(o).is_ok();
        a == NONE || a == b || b != NONE && self.possible_all(b).iter().all(is_a)
    }

    /// The types an object at a `t` position is written as: `possible_all`, or the interface
    /// itself when nothing implements it but an interface object subgraph answers for it
    pub fn written_types(&self, t: TypeId) -> &[TypeId] {
        let objs = &self.objects[t as usize];
        if !objs.is_empty() {
            return objs;
        }
        match self.lone_iobjs.binary_search(&t) {
            Ok(i) => std::slice::from_ref(&self.lone_iobjs[i]),
            Err(_) => objs,
        }
    }

    /// `may_add` anywhere at all: cheap, no types needed.
    pub fn may_add_somewhere(&self, name: u32) -> bool {
        let a = self.added();
        bit(&a.any, name) || a.at.contains_key(&name)
    }

    fn added(&self) -> &Added {
        self.added.get_or_init(|| mark_added(self))
    }

    /// Can the planner add a field called `name` where an object of type `at` (or one of
    /// its objects) sits? NONE: some type we don't know, so yes.
    pub fn may_add(&self, name: u32, at: TypeId) -> bool {
        let a = self.added();
        if bit(&a.any, name) || at == NONE {
            return true;
        }
        let Some(tys) = a.at.get(&name) else {
            return false;
        };
        // the same object can sit at both: share an object type (or are the same type)
        let mine = &self.objects[at as usize];
        tys.iter().any(|&t| {
            t == at
                || self.objects[t as usize]
                    .iter()
                    .any(|o| *o == at || mine.binary_search(o).is_ok())
        })
    }

    /// Do types that can sit side by side give field `name` different types (an interface
    /// and its object, or in some subgraph)? Two of them in one selection set need an alias then.
    #[inline]
    pub fn typed_apart(&self, name: u32) -> bool {
        bit(&self.typed_apart, name)
    }

    /// Is field `f` typed unlike a same-named field of an object type it can sit next to?
    /// Written under a type condition it needs an alias then.
    #[inline]
    pub fn field_apart(&self, f: u32) -> bool {
        bit(&self.field_apart, f)
    }
}

#[derive(Default)]
struct DirArgs<'a> {
    graph: Option<&'a str>,
    key: Option<&'a str>,
    requires: Option<&'a str>,
    provides: Option<&'a str>,
    interface: Option<&'a str>,
    member: Option<&'a str>,
    name: Option<&'a str>,
    external: bool,
    used_overridden: bool,
    label: Option<&'a str>,
    ty: Option<&'a str>,
    overrides: bool,
    unresolvable: bool,
    iface_object: bool,
    ctx_args: Option<&'a str>,
}

struct Dir<'a> {
    name: &'a str,
    args: DirArgs<'a>,
}

fn parse_dirs<'a>(lx: &mut Lex<'a>, out: &mut Vec<Dir<'a>>) -> Result<(), String> {
    out.clear();
    while lx.tk == Tk::Punct(b'@') {
        lx.bump();
        let name = lx.text();
        lx.bump();
        let mut args = DirArgs::default();
        if lx.tk == Tk::Punct(b'(') {
            lx.bump();
            while lx.tk == Tk::Name {
                let an = lx.text();
                lx.bump();
                lx.bump(); // ':'
                let (vt, v, start) = (lx.tk, lx.text(), lx.start);
                if an == "contextArguments" && lx.tk == Tk::Punct(b'[') {
                    let (a, b) = lx.group_span();
                    args.ctx_args = Some(&lx.src[a as usize..b as usize]);
                } else if matches!(lx.tk, Tk::Punct(b'[') | Tk::Punct(b'{')) {
                    lx.skip_group();
                } else {
                    lx.bump();
                }
                // values borrow the source, so an escape can't be decoded: say so, never misread it.
                // @context(name:) is matched as written too, so it gets the same checks
                let checked = name.starts_with("join__") || name == "context";
                if vt == Tk::Str
                    && checked
                    && v.contains('\\')
                    && matches!(
                        an,
                        "graph" | "name" | "member" | "overrideLabel" | "interface" | "type"
                    )
                {
                    return Err(format!("@{name}({an}:) has escapes in its string"));
                }
                // a block string keeps its backslashes, but field sets are decoded as escaped
                // text: refuse them. The args used as they are can't hold a line break either.
                if vt == Tk::Str
                    && checked
                    && lx.src[start..].starts_with("\"\"\"")
                    && (v.contains('\\')
                        || (v.contains(['\n', '\r'])
                            && matches!(
                                an,
                                "graph"
                                    | "name"
                                    | "member"
                                    | "overrideLabel"
                                    | "interface"
                                    | "type"
                            )))
                {
                    return Err(format!(
                        "@{name}({an}:) is a block string with a backslash or line break"
                    ));
                }
                let s = matches!(vt, Tk::Str | Tk::Name).then_some(v);
                match an {
                    "graph" => args.graph = s,
                    "key" => args.key = s,
                    "requires" => args.requires = s,
                    "provides" => args.provides = s,
                    "interface" => args.interface = s,
                    "member" => args.member = s,
                    "name" => args.name = s,
                    "external" => args.external = v == "true",
                    "usedOverridden" => args.used_overridden = v == "true",
                    "overrideLabel" => args.label = s,
                    "type" => args.ty = s,
                    "override" => args.overrides = true,
                    "resolvable" => args.unresolvable = v == "false",
                    "isInterfaceObject" => args.iface_object = v == "true",
                    _ => {}
                }
            }
            lx.bump(); // ')'
        }
        out.push(Dir { name, args });
    }
    Ok(())
}

struct Pending<'a> {
    keys: Vec<(TypeId, SubgraphId, &'a str, bool)>,
    // (abstract type name, object type, sg) and (member name, union, sg)
    impls: Vec<(&'a str, TypeId, SubgraphId)>,
    members: Vec<(&'a str, TypeId, SubgraphId)>,
    rets: Vec<(u32, &'a str)>,
    sg_rets: Vec<(u32, SubgraphId, &'a str)>,
    /// (field, subgraph, field set, the field's type)
    requires: Vec<(u32, SubgraphId, &'a str, TypeId)>,
    provides: Vec<(u32, SubgraphId, &'a str)>,
    ctx_args: Vec<(u32, SubgraphId, &'a str)>,
    /// progressive override labels that are on; all others are off
    labels: Vec<&'a str>,
    /// (field, a label it has)
    field_labels: Vec<(u32, &'a str)>,
}

pub fn load(src: &str) -> Result<Schema<'_>, String> {
    load_with(src, Vec::new())
}

/// Ownership of fields with an override label depends on which labels are on,
/// so a schema is loaded for one set of labels (a plan is per label set anyway).
pub fn load_with<'s>(src: &'s str, labels: Vec<&'s str>) -> Result<Schema<'s>, String> {
    let mut s = Schema {
        names: Interner::default(),
        types: Vec::new(),
        type_of_name: FxMap::default(),
        fields: Vec::new(),
        field_map: FxMap::default(),
        owners: Vec::new(),
        requires: FxMap::default(),
        provides: FxMap::default(),
        sg_typed: FxMap::default(),
        args: Vec::new(),
        sg_ret: FxMap::default(),
        sg_names: Vec::new(),
        iobjs: Vec::new(),
        partial_unions: Vec::new(),
        lone_iobjs: Vec::new(),
        query: NONE,
        mutation: NONE,
        subscription: NONE,
        typename: 0,
        names_like_ours: false,
        ctx_args: FxMap::default(),
        ctx_of: FxMap::default(),
        enums: FxMap::default(),
        objects: Vec::new(),
        typed_apart: Vec::new(),
        added: std::sync::OnceLock::new(),
        field_apart: Vec::new(),
        partial: Vec::new(),
        override_labels: Vec::new(),
        field_labels: FxMap::default(),
        labelled_readers: Vec::new(),
        labelled_requires: Vec::new(),
        fold: false,
    };
    s.typename = s.names.intern("__typename");
    for b in ["ID", "String", "Int", "Float", "Boolean"] {
        add_type(&mut s, b, Kind::Other);
    }
    let mut graph_ids: FxMap<&str, SubgraphId> = FxMap::default();
    // the graph enum first: types printed before it already name graphs
    let mut dirs = Vec::new();
    let mut lx = Lex::new(src);
    let mut at_graph_enum = false;
    while lx.tk != Tk::Eof && !at_graph_enum {
        let was_enum = lx.is("enum");
        lx.bump();
        at_graph_enum = was_enum && lx.is("join__Graph");
    }
    if at_graph_enum {
        lx.bump();
        parse_dirs(&mut lx, &mut dirs)?;
        lx.expect(b'{')?;
        while matches!(lx.tk, Tk::Name | Tk::Str) {
            // a description on the value
            if lx.tk == Tk::Str {
                lx.bump();
                continue;
            }
            let v = lx.name()?;
            parse_dirs(&mut lx, &mut dirs)?;
            // every graph says where it is: one without is a broken supergraph
            if !dirs.iter().any(|d| d.name == "join__graph") {
                return Err(format!("graph {v} has no @join__graph"));
            }
            let gname = dirs.iter().find_map(|d| d.args.name).unwrap_or(v);
            graph_ids.insert(v, s.sg_names.len() as SubgraphId);
            s.sg_names.push(gname);
        }
    }
    let mut p = Pending {
        keys: Vec::new(),
        impls: Vec::new(),
        members: Vec::new(),
        rets: Vec::new(),
        sg_rets: Vec::new(),
        requires: Vec::new(),
        provides: Vec::new(),
        ctx_args: Vec::new(),
        labels,
        field_labels: Vec::new(),
    };
    let (mut qname, mut mname, mut sname) = ("Query", "Mutation", "Subscription");
    let mut lx = Lex::new(src);
    loop {
        match lx.tk {
            Tk::Eof => break,
            Tk::Str => lx.bump(),
            Tk::Name => {
                let kw = lx.text();
                lx.bump();
                match kw {
                    "schema" => {
                        parse_dirs(&mut lx, &mut dirs)?;
                        lx.expect(b'{')?;
                        while lx.tk == Tk::Name {
                            let op = lx.name()?;
                            lx.expect(b':')?;
                            let t = lx.name()?;
                            match op {
                                "query" => qname = t,
                                "mutation" => mname = t,
                                "subscription" => sname = t,
                                _ => {}
                            }
                        }
                        lx.expect(b'}')?;
                    }
                    "directive" => {
                        lx.expect(b'@')?;
                        lx.name()?;
                        if lx.tk == Tk::Punct(b'(') {
                            lx.skip_group();
                        }
                        if lx.is("repeatable") {
                            lx.bump();
                        }
                        lx.name()?; // on
                        if lx.tk == Tk::Punct(b'|') {
                            lx.bump();
                        }
                        lx.name()?;
                        while lx.tk == Tk::Punct(b'|') {
                            lx.bump();
                            lx.name()?;
                        }
                    }
                    "extend" => return Err("extend is not supported".into()),
                    "scalar" | "enum" | "input" | "union" | "type" | "interface" => {
                        let name = lx.name()?;
                        let kind = match kw {
                            "type" => Kind::Object,
                            "interface" => Kind::Interface,
                            "union" => Kind::Union,
                            _ => Kind::Other,
                        };
                        if (kw == "type" || kw == "interface") && lx.is("implements") {
                            lx.bump();
                            if lx.tk == Tk::Punct(b'&') {
                                lx.bump();
                            }
                            lx.name()?;
                            while lx.tk == Tk::Punct(b'&') {
                                lx.bump();
                                lx.name()?;
                            }
                        }
                        parse_dirs(&mut lx, &mut dirs)?;
                        let tid = add_type(&mut s, name, kind);
                        s.types[tid as usize].hidden =
                            dirs.iter().any(|d| d.name == "inaccessible");
                        type_dirs(&mut s, &mut p, &graph_ids, tid, &dirs);
                        match kw {
                            "type" | "interface" => {
                                if lx.tk == Tk::Punct(b'{') {
                                    parse_fields(
                                        &mut lx, &mut s, &mut p, &graph_ids, tid, &mut dirs,
                                    )?;
                                }
                            }
                            "union" => {
                                for d in &dirs {
                                    if d.name == "join__unionMember" {
                                        let Some(&g) = graph_ids.get(d.args.graph.unwrap_or(""))
                                        else {
                                            continue;
                                        };
                                        p.members.push((d.args.member.unwrap_or(""), tid, g));
                                    }
                                }
                                if lx.tk == Tk::Punct(b'=') {
                                    lx.bump();
                                    if lx.tk == Tk::Punct(b'|') {
                                        lx.bump();
                                    }
                                    lx.name()?;
                                    while lx.tk == Tk::Punct(b'|') {
                                        lx.bump();
                                        lx.name()?;
                                    }
                                }
                            }
                            "enum" if lx.tk == Tk::Punct(b'{') => {
                                let values = enum_values(&mut lx, &mut dirs)?;
                                s.enums.insert(tid, values);
                            }
                            _ => {
                                if lx.tk == Tk::Punct(b'{') {
                                    lx.skip_group();
                                }
                            }
                        }
                    }
                    _ => return Err(lx.err(&format!("unexpected keyword {kw}"))),
                }
            }
            _ => return Err(lx.err("unexpected token")),
        }
    }
    finish(&mut s, p, qname, mname, sname)?;
    s.objects = (0..s.types.len() as TypeId)
        .map(|t| {
            if s.is_object(t) {
                return Box::new([t]) as Box<[TypeId]>;
            }
            let mut v: Vec<TypeId> = s.types[t as usize]
                .possible
                .iter()
                .map(|p| p.0)
                .filter(|&o| s.is_object(o))
                .collect();
            v.dedup();
            v.into()
        })
        .collect();
    s.lone_iobjs = s
        .iobjs
        .iter()
        .copied()
        .filter(|&t| s.objects[t as usize].is_empty())
        .collect();
    if !s.ctx_of.is_empty() {
        ctx_to_objects(&mut s);
    }
    mark_same(&mut s);
    mark_typed_apart(&mut s);
    mark_partial(&mut s);

    s.names_like_ours = s
        .names
        .names
        .iter()
        .any(|n| super::plan::looks_generated(n));
    Ok(s)
}

/// A context set on an interface or union is set by each of its objects too:
/// a `User` sets the context of a union it's in, wherever it sits.
#[cold]
fn ctx_to_objects(s: &mut Schema) {
    let mut add: Vec<(TypeId, u32)> = Vec::new();
    for (&t, ctxs) in &s.ctx_of {
        if s.is_object(t) {
            continue;
        }
        for &o in s.objects[t as usize].iter() {
            add.extend(ctxs.iter().map(|&c| (o, c)));
        }
    }
    for (o, c) in add {
        let v = s.ctx_of.entry(o).or_default();
        if !v.contains(&c) {
            v.push(c);
        }
    }
}

/// Finds the interfaces a subgraph has without some field of theirs, or that have an object type
/// there with one of the fields returning another type, needing `@requires` or coming from
/// elsewhere
#[cold]
fn mark_partial(s: &mut Schema) {
    let mut partial = Vec::new();
    let mut mark = |t: TypeId, g| set_bit(&mut partial, s.type_in(t, g));
    for (&(t, n), &f) in &s.field_map {
        if s.types[t as usize].kind != Kind::Interface {
            continue;
        }
        let ret = s.fields[f as usize].ret;
        let same = |o: TypeId, g: SubgraphId| {
            s.field_map.get(&(o, n)).is_some_and(|&x| {
                s.fields[x as usize].ret == ret && s.owns(x, g) && !s.has_req(x, g)
            })
        };
        for &g in &s.types[t as usize].sgs {
            if !s.owns(f, g) {
                mark(t, g);
            }
        }
        for &(o, g) in &s.types[t as usize].possible {
            if !same(o, g) {
                mark(t, g);
            }
        }
    }
    s.partial = partial;
}

#[cold]
fn mark_typed_apart(s: &mut Schema) {
    let mut by_ty: Vec<Vec<(u32, u32)>> = vec![Vec::new(); s.types.len()];
    for (&(t, n), &f) in &s.field_map {
        by_ty[t as usize].push((n, f));
    }
    let mut seen: FxMap<u32, (TypeId, u16, u8)> = FxMap::default();
    let mut bits: Vec<u64> = Vec::new();
    let mut fields: Vec<u64> = Vec::new();
    let sig = |f: u32| {
        let fd = &s.fields[f as usize];
        (fd.ret, fd.non_null, fd.list_depth())
    };
    for t in 0..s.types.len() as TypeId {
        if s.is_object(t) {
            continue;
        }
        // an interface's own field typed unlike an object's (`id: ID` next to `id: ID!`)
        for &(n, f) in &by_ty[t as usize] {
            let apart = s.objects[t as usize]
                .iter()
                .any(|&o| s.field_map.get(&(o, n)).is_some_and(|&g| sig(g) != sig(f)));
            if apart {
                set_bit(&mut bits, n);
            }
        }
        if s.objects[t as usize].len() < 2 {
            continue;
        }
        seen.clear();
        for &o in s.objects[t as usize].iter() {
            for &(n, f) in &by_ty[o as usize] {
                let sig = sig(f);
                let first = *seen.entry(n).or_insert(sig);
                if first == sig {
                    continue;
                }
                set_bit(&mut bits, n);
                // two object types with different object types there is fine, their
                // sub-selections differ anyway; leaf types or list/null wrapping must agree
                let leaves = s.types[first.0 as usize].kind == Kind::Other
                    && s.types[sig.0 as usize].kind == Kind::Other;
                if leaves || (first.1, first.2) != (sig.1, sig.2) {
                    set_bit(&mut fields, f);
                }
            }
        }
    }
    // a subgraph's own type can clash there too
    let mut typed_names = Vec::new();
    for &(f, _) in s.sg_typed.keys() {
        set_bit(&mut bits, s.fields[f as usize].name);
        set_bit(&mut typed_names, s.fields[f as usize].name);
    }
    // the shape a subgraph's fields of a name have, and whether they differ
    let mut shapes: FxMap<(u32, SubgraphId), (Shape, bool)> = FxMap::default();
    for &(n, f) in by_ty.iter().flatten().filter(|x| bit(&typed_names, x.0)) {
        for &g in s.owners(f) {
            let shape = s.leaf_shape_in(f, g);
            let (first, apart) = shapes.entry((n, g)).or_insert((shape, false));
            *apart |= *first != shape;
        }
    }
    for &(f, g) in s.sg_typed.keys() {
        let marks = &mut s.fields[f as usize].marks;
        *marks |= M_APART | M_SG_TYPED;
        if shapes
            .get(&(s.fields[f as usize].name, g))
            .is_some_and(|x| x.1)
        {
            s.fields[f as usize].marks |= M_SG_TYPED_APART;
        }
    }
    s.typed_apart = bits;
    for (i, f) in s.fields.iter_mut().enumerate() {
        if bit(&fields, i as u32) {
            f.marks |= M_APART;
        }
    }
    s.field_apart = fields;
}

/// Where the planner may add each name, see `Schema::may_add`.
struct Added {
    /// name -> types (as written, sorted) it's in a key, `@requires`, `@provides` or
    /// context selection at
    at: FxMap<u32, Vec<TypeId>>,
    /// bit per name: in a selection we couldn't follow the types of, so anywhere
    any: Vec<u64>,
}

/// Builds `Added`: every name in a key, `@requires`, `@provides` or context
/// selection, with the type it's read at.
#[cold]
fn mark_added(s: &Schema) -> Added {
    let mut at: FxMap<u32, Vec<TypeId>> = FxMap::default();
    let mut any: Vec<u64> = Vec::new();
    let mut parent = vec![NONE; s.fields.len()];
    for (&(t, _), &f) in &s.field_map {
        parent[f as usize] = t;
    }
    for (t, def) in s.types.iter().enumerate() {
        for k in &def.keys {
            walk_added(s, t as TypeId, &k.sel, &mut at, &mut any);
        }
    }
    for (&(f, _), sel) in &s.requires {
        walk_added(s, parent[f as usize], sel, &mut at, &mut any);
    }
    for (&(f, _), sel) in &s.provides {
        walk_added(s, s.fields[f as usize].ret, sel, &mut at, &mut any);
    }
    for args in s.ctx_args.values() {
        for a in args {
            let mut found = false;
            for (&t, ctxs) in &s.ctx_of {
                if ctxs.contains(&a.ctx) {
                    found = true;
                    walk_added(s, t, &a.sel, &mut at, &mut any);
                }
            }
            if !found {
                walk_added(s, NONE, &a.sel, &mut at, &mut any);
            }
        }
    }
    for v in at.values_mut() {
        v.sort_unstable();
        v.dedup();
    }
    Added { at, any }
}

fn walk_added(
    s: &Schema,
    t: TypeId,
    sel: &KeySel,
    at: &mut FxMap<u32, Vec<TypeId>>,
    any: &mut Vec<u64>,
) {
    for (n, sub) in &sel.fields {
        if t == NONE {
            set_bit(any, *n);
        } else {
            at.entry(*n).or_default().push(t);
        }
        if sub.fields.is_empty() && sub.on.is_empty() {
            continue;
        }
        let ret = if t == NONE {
            NONE
        } else {
            s.field(t, *n).map_or(NONE, |f| s.fields[f as usize].ret)
        };
        walk_added(s, ret, sub, at, any);
    }
    for (tn, sub) in &sel.on {
        let u = s.type_of_name.get(tn).copied().unwrap_or(NONE);
        walk_added(s, u, sub, at, any);
    }
}

pub(super) fn set_bit(bits: &mut Vec<u64>, i: u32) {
    let w = i as usize / 64;
    if bits.len() <= w {
        bits.resize(w + 1, 0);
    }
    bits[w] |= 1 << (i % 64);
}

pub(super) fn bit(bits: &[u64], i: u32) -> bool {
    bits.get(i as usize / 64)
        .is_some_and(|w| w & 1 << (i % 64) != 0)
}

/// Sets `F_SAME` on interface fields
fn mark_same(s: &mut Schema) {
    let iface: Vec<(TypeId, u32, u32)> = s
        .field_map
        .iter()
        .filter(|((t, _), _)| s.types[*t as usize].kind == Kind::Interface)
        .map(|(&(t, n), &f)| (t, n, f))
        .collect();
    for (t, name, f) in iface {
        let sig = |o: TypeId| {
            s.field(o, name).map(|g| {
                let g = &s.fields[g as usize];
                (g.ret, g.list_depth(), g.non_null)
            })
        };
        let objs = s.possible_all(t);
        let first = objs.first().map(|&o| sig(o));
        let same = objs.iter().all(|&o| {
            let sg = sig(o);
            sg.is_some() && Some(sg) == first
        });
        if same {
            s.fields[f as usize].flags |= F_SAME;
        }
    }
}

/// The values of an enum, `{` next.
fn enum_values<'a>(lx: &mut Lex<'a>, dirs: &mut Vec<Dir<'a>>) -> Result<Vec<&'a str>, String> {
    lx.expect(b'{')?;
    let mut values = Vec::new();
    loop {
        if lx.tk == Tk::Str {
            lx.bump();
        }
        if lx.tk != Tk::Name {
            break;
        }
        let v = lx.name()?;
        parse_dirs(lx, dirs)?;
        // clients never see an inaccessible value, so the run nulls it like any unknown one
        if !dirs.iter().any(|d| d.name == "inaccessible") {
            values.push(v);
        }
    }
    lx.expect(b'}')?;
    Ok(values)
}

/// `FieldDef::non_null` from a type as written, `[[Int!]]!` say.
fn non_null_bits(written: &str, depth: u8) -> u16 {
    let mut bits = 0u16;
    let mut level = depth as i32;
    for c in written.bytes().skip(depth as usize) {
        match c {
            b'!' if level >= 0 => bits |= 1 << level,
            b']' => level -= 1,
            _ => {}
        }
    }
    bits
}

fn add_type<'a>(s: &mut Schema<'a>, name: &'a str, kind: Kind) -> TypeId {
    let n = s.names.intern(name);
    let id = s.types.len() as TypeId;
    s.types.push(TypeDef {
        name: n,
        kind,
        sgs: Vec::new(),
        keys: Vec::new(),
        possible: Vec::new(),
        iobj: Vec::new(),
        hidden: false,
    });
    s.type_of_name.insert(n, id);
    id
}

fn type_dirs<'a>(
    s: &mut Schema<'a>,
    p: &mut Pending<'a>,
    graphs: &FxMap<&'a str, SubgraphId>,
    tid: TypeId,
    dirs: &[Dir<'a>],
) {
    for d in dirs {
        if d.name == "context" {
            if let Some(n) = d.args.name {
                let n = s.names.intern(n);
                s.ctx_of.entry(tid).or_default().push(n);
            }
            continue;
        }
        let Some(&g) = d.args.graph.and_then(|g| graphs.get(g)) else {
            continue;
        };
        match d.name {
            "join__type" => {
                let t = &mut s.types[tid as usize];
                if !t.sgs.contains(&g) {
                    t.sgs.push(g);
                }
                if d.args.iface_object && !t.iobj.contains(&g) {
                    t.iobj.push(g);
                }
                if let Some(k) = d.args.key {
                    p.keys.push((tid, g, k, !d.args.unresolvable));
                }
            }
            "join__implements" => p.impls.push((d.args.interface.unwrap_or(""), tid, g)),
            _ => {}
        }
    }
}

fn parse_fields<'a>(
    lx: &mut Lex<'a>,
    s: &mut Schema<'a>,
    p: &mut Pending<'a>,
    graphs: &FxMap<&'a str, SubgraphId>,
    tid: TypeId,
    dirs: &mut Vec<Dir<'a>>,
) -> Result<(), String> {
    lx.expect(b'{')?;
    loop {
        if lx.tk == Tk::Str {
            lx.bump();
        }
        if lx.tk != Tk::Name {
            break;
        }
        let fname = lx.name()?;
        if lx.tk == Tk::Punct(b'(') {
            let (a, b) = lx.group_span();
            let field = s.fields.len() as u32;
            s.args.push((field, &lx.src[a as usize..b as usize]));
        }
        lx.expect(b':')?;
        let mut written = String::new();
        let mut depth = 0u8;
        while lx.tk == Tk::Punct(b'[') {
            written.push('[');
            depth = depth.saturating_add(1);
            lx.bump();
        }
        // the list depth is 4 bits of `flags`, its non-null levels 16 bits of `non_null`
        if depth > 15 {
            return Err(format!("{fname} has lists nested more than 15 deep"));
        }
        let list = depth > 0;
        let ret = lx.name()?;
        written.push_str(ret);
        while matches!(lx.tk, Tk::Punct(b'!') | Tk::Punct(b']')) {
            written.push(if lx.tk == Tk::Punct(b'!') { '!' } else { ']' });
            lx.bump();
        }
        parse_dirs(lx, dirs)?;
        let non_null = non_null_bits(&written, depth);
        let fid = s.fields.len() as u32;
        let name = s.names.intern(fname);
        let own_start = s.owners.len() as u32;
        let mut flags = if list { F_LIST } else { 0 } | depth << LIST_SHIFT;
        let mut any_join = false;
        let mut marks = 0;
        for d in dirs.iter().filter(|d| d.name == "join__field") {
            // a bare `@join__field`: no subgraph that has the type resolves
            // it, it comes from an interface object
            any_join = true;
            let Some(&g) = d.args.graph.and_then(|g| graphs.get(g)) else {
                continue;
            };
            // with a label: the overriding subgraph (the one with `override:`)
            // owns it when the label is on, the overridden one when it's off
            if let Some(l) = d.args.label {
                marks |= M_LABELLED;
                p.field_labels.push((fid, l));
                s.labelled_requires
                    .extend(d.args.requires.map(|set| (fid, set)));
                if d.args.ctx_args.is_some() {
                    s.labelled_readers.push(fid);
                }
                if !s.override_labels.contains(&l) {
                    s.override_labels.push(l);
                }
            }
            let owns = match d.args.label {
                Some(l) => p.labels.contains(&l) == d.args.overrides,
                None => !d.args.used_overridden,
            };
            if d.args.external || !owns {
                continue;
            }
            // only a subgraph that resolves the field can provide below it
            if let Some(pr) = d.args.provides {
                flags |= F_PROVIDES;
                p.provides.push((fid, g, pr));
            }
            // this subgraph declares another type (e.g. nullable where the supergraph isn't)
            let sg_written = d.args.ty.map(|t| t.split_whitespace().collect::<String>());
            if let Some(w) = sg_written.filter(|w| *w != written) {
                let depth = w.bytes().take_while(|&c| c == b'[').count() as u8;
                s.sg_typed
                    .insert((fid, g), (non_null_bits(&w, depth), depth));
                let named =
                    d.args.ty.unwrap_or_default().trim_matches(|c: char| {
                        c == '[' || c == ']' || c == '!' || c.is_whitespace()
                    });
                if named != ret {
                    p.sg_rets.push((fid, g, named));
                }
            }
            if let Some(r) = d.args.requires {
                flags |= F_REQUIRES;
                p.requires.push((fid, g, r, tid));
            }
            // fetched like a field with @requires (an entity fetch of its own)
            if let Some(c) = d.args.ctx_args {
                flags |= F_REQUIRES;
                p.ctx_args.push((fid, g, c));
            }
            s.owners.push(g);
        }
        if !any_join {
            let sgs = s.types[tid as usize].sgs.clone();
            s.owners.extend(sgs);
        }
        let own_len = s.owners.len() as u32 - own_start;
        s.fields.push(FieldDef {
            name,
            ret: NONE,
            own_start,
            own_len,
            flags,
            marks,
            non_null,
        });
        p.rets.push((fid, ret));
        s.field_map.insert((tid, name), fid);
    }
    lx.expect(b'}')
}

fn finish<'a>(
    s: &mut Schema<'a>,
    p: Pending<'a>,
    q: &str,
    m: &str,
    sub: &str,
) -> Result<(), String> {
    s.override_labels.sort_unstable();
    for (fid, label) in p.field_labels {
        // more than 64 labels are refused, see `PlannerSchemas::new`
        if let Ok(i @ 0..64) = s.override_labels.binary_search(&label) {
            *s.field_labels.entry(fid).or_default() |= 1 << i;
        }
    }
    for (fid, ret) in p.rets {
        s.fields[fid as usize].ret = s
            .type_by_name(ret)
            .ok_or_else(|| format!("unknown type {ret}"))?;
    }
    for (fid, g, ret) in p.sg_rets {
        if let Some(t) = s.type_by_name(ret) {
            s.sg_ret.insert((fid, g), t);
        }
    }
    for (iface, obj, g) in p.impls {
        let Some(a) = s.type_by_name(iface) else {
            continue;
        };
        s.types[a as usize].possible.push((obj, g));
    }
    for (member, u, g) in p.members {
        let Some(o) = s.type_by_name(member) else {
            continue;
        };
        s.types[u as usize].possible.push((o, g));
    }
    for t in s.types.iter_mut() {
        t.possible.sort_unstable();
        t.possible.dedup();
    }
    // types with more than one key: sorted below
    let mut multi = Vec::new();
    for (tid, g, k, resolvable) in p.keys {
        let sel = parse_key(s, k)?;
        known_fields(s, tid, &sel)?;
        let keys = &mut s.types[tid as usize].keys;
        keys.push(Key {
            sg: g,
            resolvable,
            sel,
        });
        if keys.len() == 2 {
            multi.push(tid);
        }
    }
    // smallest first: the planner takes the first key that works, and a smaller one
    // means fewer fields fetched first and sent in every representation
    for tid in multi {
        s.types[tid as usize].keys.sort_by_key(|k| k.sel.size());
    }
    for (fid, g, r, tid) in p.requires {
        let sel = parse_key(s, r)?;
        known_fields(s, tid, &sel)?;
        let sel = inline_on(s, tid, sel);
        s.requires.insert((fid, g), sel);
    }
    for (fid, g, text) in p.ctx_args {
        let args = parse_ctx_args(s, text)?;
        s.requires.entry((fid, g)).or_default();
        s.ctx_args.insert((fid, g), args);
    }
    for (fid, g, r) in p.provides {
        let sel = parse_key(s, r)?;
        // on the subgraph's own return type when it narrows the field's
        let ret = s.sg_ret.get(&(fid, g)).copied();
        known_fields(s, ret.unwrap_or(s.fields[fid as usize].ret), &sel)?;
        s.provides.insert((fid, g), sel);
    }
    s.iobjs = (0..s.types.len() as TypeId)
        .filter(|&t| !s.types[t as usize].iobj.is_empty())
        .collect();
    s.partial_unions = (0..s.types.len() as TypeId)
        .filter(|&t| {
            let ty = &s.types[t as usize];
            matches!(ty.kind, Kind::Union)
                && ty
                    .possible
                    .chunk_by(|a, b| a.0 == b.0)
                    .any(|m| m.len() < ty.sgs.len())
        })
        .collect();
    s.query = s.type_by_name(q).unwrap_or(NONE);
    s.mutation = s.type_by_name(m).unwrap_or(NONE);
    s.subscription = s.type_by_name(sub).unwrap_or(NONE);
    Ok(())
}

/// `[{context: "c", name: "a", type: "T", selection: "{ f }"}, ...]`
#[cold]
fn parse_ctx_args<'a>(s: &mut Schema<'a>, text: &'a str) -> Result<Vec<CtxArg<'a>>, String> {
    let mut out = Vec::new();
    let mut lx = Lex::new(text);
    let (mut ctx, mut name, mut ty, mut sel) = ("", "", "", "");
    while lx.tk != Tk::Eof {
        if lx.tk == Tk::Punct(b'}') {
            out.push(CtxArg {
                ctx: s.names.intern(ctx),
                name,
                ty,
                sel: parse_field_set(s, sel, true)?,
            });
        }
        if lx.tk != Tk::Name {
            lx.bump();
            continue;
        }
        let an = lx.text();
        lx.bump();
        lx.bump(); // ':'
        let v = lx.text();
        // these print as names and types, an escape can't be decoded there
        if matches!(an, "context" | "name" | "type") && v.contains('\\') {
            return Err(format!("contextArguments {an} has escapes in its string"));
        }
        match an {
            "context" => ctx = v,
            "name" => name = v,
            "type" => ty = v,
            "selection" => sel = v,
            _ => {}
        }
        lx.bump();
    }
    Ok(out)
}

fn parse_key<'a>(s: &mut Schema<'a>, text: &'a str) -> Result<KeySel, String> {
    let mut sel = parse_field_set(s, text, false)?;
    // representations always carry __typename: `key: "__typename"` is an empty key
    let tn = s.names.intern("__typename");
    if let Some(i) = sel.fields.iter().position(|(n, _)| *n == tn) {
        sel.fields.remove(i);
        sel.fargs.remove(i);
    }
    Ok(sel)
}

/// A field set as written: a @fromContext selection can be just `{ __typename }`.
/// `braced` lets the whole set sit in one pair of braces, read after escapes are undone
fn parse_field_set<'a>(s: &mut Schema<'a>, text: &'a str, braced: bool) -> Result<KeySel, String> {
    // field sets are strings: undo the escapes before reading them. The decoded text is
    // local, so names are looked up (they're all in the interner by now), never borrowed
    if text.contains('\\') {
        let text =
            unescape(text).ok_or_else(|| format!("malformed escape in field set \"{text}\""))?;
        // an unknown name is no field or type anywhere, known_fields would refuse it anyway
        let look = |i: &mut Interner<'a>, n: &str| {
            i.get(n)
                .ok_or_else(|| format!("field set names {n} which isn't there"))
        };
        return read_field_set(s, &text, braced, look);
    }
    read_field_set(s, text, braced, |i, n| Ok(i.intern(n)))
}

/// The text a string token's inside stands for (`\n`, `\t`, `\uXXXX`, surrogate pairs...)
pub(crate) fn unescape(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    let mut hi: Option<u32> = None;
    while let Some(c) = chars.next() {
        if c != '\\' {
            if hi.is_some() {
                return None;
            }
            out.push(c);
            continue;
        }
        let e = chars.next()?;
        if e != 'u' {
            if hi.is_some() {
                return None;
            }
            out.push(match e {
                '"' | '\\' | '/' => e,
                'b' => '\u{8}',
                'f' => '\u{c}',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                _ => return None,
            });
            continue;
        }
        let hex: String = chars.by_ref().take(4).collect();
        let n = u32::from_str_radix(&hex, 16)
            .ok()
            .filter(|_| hex.len() == 4)?;
        match (hi.take(), n) {
            (Some(h), 0xDC00..=0xDFFF) => out.push(char::from_u32(
                0x10000 + ((h - 0xD800) << 10) + (n - 0xDC00),
            )?),
            (Some(_), _) | (None, 0xDC00..=0xDFFF) => return None,
            (None, 0xD800..=0xDBFF) => hi = Some(n),
            (None, _) => out.push(char::from_u32(n)?),
        }
    }
    if hi.is_some() {
        return None;
    }
    Some(out)
}

fn read_field_set<'l, 'a>(
    s: &mut Schema<'a>,
    text: &'l str,
    braced: bool,
    mut name_of: impl FnMut(&mut Interner<'a>, &'l str) -> Result<u32, String>,
) -> Result<KeySel, String> {
    let mut lx = Lex::new(text);
    let wrapped = braced && lx.tk == Tk::Punct(b'{');
    if wrapped {
        lx.bump();
    }
    let sel = parse_key_sel(s, &mut lx, &mut name_of)?;
    if wrapped {
        lx.expect(b'}')?;
    }
    // anything left is a field set we can't read: refused, not cut short
    if lx.tk != Tk::Eof {
        return Err(format!("malformed field set \"{text}\""));
    }
    Ok(sel)
}

/// `... on U { }` on an object `t` that `U` covers becomes `t`'s own fields, and one that can't
/// match goes: the representation has no `__typename` to test it with at such a place
fn inline_on(s: &Schema<'_>, t: TypeId, sel: KeySel) -> KeySel {
    let KeySel {
        fields,
        fargs,
        on,
        args,
    } = sel;
    let mut out = KeySel {
        fields: Vec::new(),
        fargs: Vec::new(),
        on: Vec::new(),
        args,
    };
    for ((n, sub), a) in fields.into_iter().zip(fargs) {
        let ret = s.field(t, n).map_or(NONE, |f| s.fields[f as usize].ret);
        let sub = if ret == NONE {
            sub
        } else {
            inline_on(s, ret, sub)
        };
        add_field(&mut out, n, a, sub);
    }
    let obj = s.is_object(t);
    for (tn, sub) in on {
        let u = s.type_of_name[&tn];
        if !obj {
            out.on.push((tn, inline_on(s, u, sub)));
        } else if u == t || s.types[u as usize].possible.iter().any(|&(o, _)| o == t) {
            let sub = inline_on(s, t, sub);
            for ((n, f), a) in sub.fields.into_iter().zip(sub.fargs) {
                add_field(&mut out, n, a, f);
            }
        }
    }
    out
}

/// Adds field `n` to `sel`, merged into one already there with the same arguments
fn add_field(sel: &mut KeySel, n: u32, a: String, sub: KeySel) {
    let Some(i) = sel
        .fields
        .iter()
        .zip(&sel.fargs)
        .position(|((m, _), b)| *m == n && *b == a)
    else {
        sel.fields.push((n, sub));
        sel.fargs.push(a);
        return;
    };
    let prev = &mut sel.fields[i].1;
    prev.args |= sub.args;
    for ((m, f), b) in sub.fields.into_iter().zip(sub.fargs) {
        add_field(prev, m, b, f);
    }
    prev.on.extend(sub.on);
}

/// Every field a key / @requires / @provides field set names is on its type: one that isn't
/// is a broken supergraph, refused at load
fn known_fields(s: &Schema<'_>, t: TypeId, sel: &KeySel) -> Result<(), String> {
    for (n, sub) in &sel.fields {
        if *n == s.typename {
            continue;
        }
        let Some(f) = s.field(t, *n) else {
            let ty = s.names.name(s.types[t as usize].name);
            return Err(format!(
                "field set names {ty}.{} which isn't there",
                s.names.name(*n)
            ));
        };
        known_fields(s, s.fields[f as usize].ret, sub)?;
    }
    for (on, sub) in &sel.on {
        let Some(&o) = s.type_of_name.get(on) else {
            return Err(format!(
                "field set names type {} which isn't there",
                s.names.name(*on)
            ));
        };
        known_fields(s, o, sub)?;
    }
    Ok(())
}

/// `name_of` turns a name into its id: it interns for text that lives as long as the schema, and
/// only looks up for decoded (short-lived) text
fn parse_key_sel<'l, 'a>(
    s: &mut Schema<'a>,
    lx: &mut Lex<'l>,
    name_of: &mut impl FnMut(&mut Interner<'a>, &'l str) -> Result<u32, String>,
) -> Result<KeySel, String> {
    let mut out = KeySel::default();
    loop {
        if lx.tk == Tk::Spread {
            lx.bump();
            // `... { }` with no type condition: its fields are right here
            if lx.tk == Tk::Punct(b'{') {
                lx.bump();
                let sub = parse_key_sel(s, lx, name_of)?;
                lx.expect(b'}')?;
                out.fields.extend(sub.fields);
                out.fargs.extend(sub.fargs);
                out.on.extend(sub.on);
                out.args |= sub.args;
                continue;
            }
            if !lx.is("on") {
                return Err("fragment spread in a field set".into());
            }
            lx.bump();
            let t = name_of(&mut s.names, lx.name()?)?;
            lx.expect(b'{')?;
            let sub = parse_key_sel(s, lx, name_of)?;
            lx.expect(b'}')?;
            out.on.push((t, sub));
            continue;
        }
        if lx.tk != Tk::Name {
            break;
        }
        let n = name_of(&mut s.names, lx.name()?)?;
        let mut args = String::new();
        if lx.tk == Tk::Punct(b'(') {
            let (a, b) = lx.group_span();
            args = lx.src[a as usize..b as usize].to_string();
            out.args = true;
        }
        out.fargs.push(args);
        let mut sub = KeySel::default();
        if lx.tk == Tk::Punct(b'{') {
            lx.bump();
            sub = parse_key_sel(s, lx, name_of)?;
            lx.expect(b'}')?;
        }
        out.fields.push((n, sub));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_planner::planner::{op, plan};

    const TYPES: &str = r#"
schema { query: Query }
type Query @join__type(graph: A) { me: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") { id: ID! name: String @join__field(graph: B) }
union U @join__unionMember(graph: NOPE, member: "User") = User
"#;

    // odd but valid ways to write the graph enum all still load and plan across both graphs
    #[test]
    fn graph_enum_written_oddly() {
        let enums = [
            "enum  join__Graph { A @join__graph(name: \"a\", url: \"\") B @join__graph(name: \"b\", url: \"\") }",
            "enum # hi\n join__Graph { A @join__graph(name: \"a\", url: \"\") B @join__graph(name: \"b\", url: \"\") }",
            "\"enum join__Graph is a thing\" scalar X\nenum join__Graph { \"the a one\" A @join__graph(name: \"a\", url: \"\") \"\"\"the b\"\"\" B @join__graph(name: \"b\", url: \"\") }",
        ];
        for e in enums {
            let src = format!("{TYPES}{e}");
            let s = load(&src).unwrap_or_else(|er| panic!("{er}: {e}"));
            assert_eq!(s.sg_names, ["a", "b"], "{e}");
            let o = op::parse("{ me { name } }", &s).unwrap();
            assert_eq!(plan::plan(&s, &o).fetches.len(), 2, "{e}");
        }
    }

    // an escape in a graph-name style string is an error, not a silently different value
    #[test]
    fn escaped_directive_string_is_rejected() {
        let src = format!(
            "{TYPES}enum join__Graph {{ A @join__graph(name: \"a\", url: \"\") B @join__graph(name: \"b\\u0021\", url: \"\") }}"
        );
        let err = load(&src).err().expect("should reject");
        assert!(err.contains("escapes"), "{err}");
        let src = format!("{TYPES}enum join__Graph {{ A @join__graph(name: \"a\", url: \"\") }} type X @join__implements(graph: A, interface: \"I\\u0041\")");
        let err = load(&src).err().expect("should reject");
        assert!(err.contains("escapes"), "{err}");
    }

    #[test]
    fn block_string_with_backslash_or_newline_is_rejected() {
        let g = "enum join__Graph { A @join__graph(name: \"a\", url: \"\") B @join__graph(name: \"b\", url: \"\") }";
        let with = |key: &str| {
            format!(
                "{}{g}",
                TYPES.replace("key: \"id\"", &format!("key: {key}"))
            )
        };
        let err = load(&with("\"\"\"i\\u0064\"\"\""))
            .err()
            .expect("should reject");
        assert!(err.contains("block string"), "{err}");
        // a line break is fine in a field set, not in an override label
        assert!(load(&with("\"\"\"\n  id\n\"\"\"")).is_ok());
        let label = "\"\"\"\n  percent(100)\n\"\"\"";
        let src = format!("{TYPES}{g} type Y @join__type(graph: A) {{ f: Int @join__field(graph: A, overrideLabel: {label}) }}");
        let err = load(&src).err().expect("should reject");
        assert!(err.contains("block string"), "{err}");
        assert!(load(&with("\"\"\"id\"\"\"")).is_ok());
    }

    #[test]
    fn escaped_context_argument_name_is_rejected() {
        let g = "enum join__Graph { A @join__graph(name: \"a\", url: \"\") }";
        let src = format!(
            r#"{TYPES}{g} type X @join__type(graph: A) {{ f(a: Int): Int @join__field(graph: A, contextArguments: [{{context: "c", name: "a\u0062", type: "T", selection: "{{ f }}"}}]) }}"#
        );
        let err = load(&src).err().expect("should reject");
        assert!(err.contains("escapes"), "{err}");
    }

    const CTX: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") B @join__graph(name: "b", url: "") }
type Query @join__type(graph: A) { ps: [P] @join__field(graph: A) }
type P @join__type(graph: A, key: "id") @context(name: NAME) {
  id: ID!
  currency: String @join__field(graph: A)
  items: [I] @join__field(graph: A)
}
type I @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  price: String @join__field(graph: B, contextArguments: [{context: "c", name: "cur", type: "String", selection: SEL}])
}
"#;

    // a provider name is matched as written: an escape or a multiline block string there would
    // quietly be a different name, so it's refused like the join ones
    #[test]
    fn escaped_context_name_is_rejected() {
        let ctx = |name: &str| {
            CTX.replace("NAME", name)
                .replace("SEL", r#""{ currency }""#)
        };
        assert!(load(&ctx(r#""c""#)).is_ok());
        let err = load(&ctx(r#""\u0063""#)).err().expect("should reject");
        assert!(err.contains("escapes"), "{err}");
        let err = load(&ctx("\"\"\"\nc\n\"\"\""))
            .err()
            .expect("should reject");
        assert!(err.contains("block string"), "{err}");
    }

    // escaped whitespace or braces around a context selection are undone before the braces go
    #[test]
    fn escaped_text_around_context_selection() {
        for sel in [
            r#""\n{ currency }\n""#,
            r#""\u007b currency \u007d""#,
            r#""{ currency }""#,
        ] {
            let src = CTX.replace("NAME", r#""c""#).replace("SEL", sel);
            let s = load(&src).unwrap_or_else(|er| panic!("{er}: {sel}"));
            let args = s.ctx_args.values().next().expect("ctx args");
            let cur = s.names.get("currency").unwrap();
            assert_eq!(args[0].sel.fields.len(), 1, "{sel}");
            assert_eq!(args[0].sel.fields[0].0, cur, "{sel}");
        }
    }

    // composition prints tab / CRLF indented field sets as `\t` / `\r\n`: they load and plan
    #[test]
    fn escaped_whitespace_in_field_sets() {
        let src = format!(
            "{}enum join__Graph {{ A @join__graph(name: \"a\", url: \"\") B @join__graph(name: \"b\", url: \"\") }}",
            TYPES.replace("key: \"id\"", "key: \"\\r\\n\\t\\u0069d\\n\"")
        );
        let s = load(&src).unwrap_or_else(|er| panic!("{er}"));
        let o = op::parse("{ me { name } }", &s).unwrap();
        assert_eq!(plan::plan(&s, &o).fetches.len(), 2);
    }

    #[test]
    fn unescape_covers_the_spec() {
        assert_eq!(
            unescape(r"a\tb\r\n\/\u0041\uD83D\uDE00").as_deref(),
            Some("a\tb\r\n/A\u{1F600}")
        );
        assert_eq!(unescape(r"\uD83D"), None);
        assert_eq!(unescape(r"\q"), None);
    }
}
