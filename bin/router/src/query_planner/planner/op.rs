// Operation parser: keeps the query as written, in flat tables. No inlining.

use super::lex::{FxMap, Interner, Lex, Tk};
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
    pub sig: u32,
    /// same id = same field including its whole sub-selection (as written)
    pub full: u32,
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
    let mut frag_names: Vec<&str> = Vec::new();
    let mut spread_names: Vec<&str> = Vec::new();
    let mut lx = Lex::new(src);
    let mut p = P {
        schema,
        stack: Vec::new(),
        cons: FxMap::default(),
        spread_names: &mut spread_names,
    };
    while lx.tk != Tk::Eof {
        if lx.is("fragment") {
            lx.bump();
            let name = span(&lx);
            frag_names.push(lx.name()?);
            if !lx.is("on") {
                return Err(lx.err("expected 'on'"));
            }
            lx.bump();
            let cond = span(&lx);
            lx.name()?;
            lx.skip_directives();
            let set = p.set(&mut lx, &mut op)?;
            op.frags.push(Frag { name, cond, set });
            continue;
        }
        if name.is_some() && !named(&lx, name) {
            skip_operation(&mut lx);
            continue;
        }
        if op.root != NONE {
            return Err("only one operation per document".into());
        }
        if lx.tk == Tk::Name {
            match lx.text() {
                "query" => {}
                "mutation" => op.mutation = true,
                "subscription" => op.subscription = true,
                other => return Err(format!("{other} operations are not supported")),
            }
            lx.bump();
            if lx.tk == Tk::Name {
                lx.bump();
            }
            if lx.tk == Tk::P(b'(') {
                var_defs(&mut lx, &mut op)?;
            }
            lx.skip_directives();
        }
        op.root = p.set(&mut lx, &mut op)?;
    }
    for (i, name) in spread_names.iter().enumerate() {
        let f = frag_names
            .iter()
            .position(|n| n == name)
            .ok_or_else(|| format!("unknown fragment {name}"))?;
        op.spreads[i].frag = f as u32;
    }
    if op.root == NONE {
        return Err("no operation".into());
    }
    Ok(op)
}

/// Is the operation `lx` is at called `name`
fn named(lx: &Lex, name: Option<&str>) -> bool {
    if lx.tk != Tk::Name {
        return false; // `{ … }`, no name
    }
    let mut ahead = lx.clone();
    ahead.bump();
    ahead.tk == Tk::Name && Some(ahead.text()) == name
}

/// Past the operation `lx` is at: keyword, name, variables, directives and selection set
fn skip_operation(lx: &mut Lex) {
    if lx.tk == Tk::Name {
        lx.bump();
        if lx.tk == Tk::Name {
            lx.bump();
        }
    }
    if lx.tk == Tk::P(b'(') {
        lx.group_span();
    }
    lx.skip_directives();
    if lx.tk == Tk::P(b'{') {
        lx.group_span();
    }
}

fn span(lx: &Lex) -> Span {
    (lx.start as u32, lx.end as u32)
}

fn var_defs(lx: &mut Lex, op: &mut Op) -> Result<(), String> {
    lx.expect(b'(')?;
    while lx.tk == Tk::P(b'$') {
        let start = lx.start as u32;
        lx.bump();
        let name = span(lx);
        lx.name()?;
        lx.expect(b':')?;
        let mut end = lx.end;
        // type, default value and directives run until the next '$' or ')'
        let mut depth = 0;
        loop {
            match lx.tk {
                Tk::P(b'$') | Tk::P(b')') if depth == 0 => break,
                Tk::P(b'(') | Tk::P(b'[') | Tk::P(b'{') => depth += 1,
                Tk::P(b')') | Tk::P(b']') | Tk::P(b'}') => depth -= 1,
                Tk::Eof => return Err("unterminated variables".into()),
                _ => {}
            }
            end = lx.end;
            lx.bump();
        }
        op.vars.push((name, (start, end as u32)));
    }
    lx.expect(b')')
}

struct P<'s, 'n, 'a> {
    schema: &'s Schema<'s>,
    stack: Vec<(Sel, u64)>,
    cons: FxMap<Vec<u64>, u32>,
    spread_names: &'n mut Vec<&'a str>,
}

impl<'s, 'n, 'a> P<'s, 'n, 'a> {
    fn set(&mut self, lx: &mut Lex<'a>, op: &mut Op<'a>) -> Result<u32, String> {
        lx.expect(b'{')?;
        let mark = self.stack.len();
        while lx.tk != Tk::P(b'}') {
            let sel = self.selection(lx, op)?;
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
        lx.bump();
        let start = op.items.len() as u32;
        let codes: Vec<u64> = self.stack[mark..].iter().map(|x| x.1).collect();
        op.items.extend(self.stack.drain(mark..).map(|x| x.0));
        op.sets.push((start, op.items.len() as u32));
        let sig = self.cons(codes);
        op.set_sig.push(sig);
        Ok(op.sets.len() as u32 - 1)
    }

    fn cons(&mut self, v: Vec<u64>) -> u32 {
        let n = self.cons.len() as u32;
        *self.cons.entry(v).or_insert(n)
    }

    fn selection(&mut self, lx: &mut Lex<'a>, op: &mut Op<'a>) -> Result<(Sel, u64), String> {
        if lx.tk == Tk::Spread {
            lx.bump();
            if lx.tk == Tk::Name && !lx.is("on") {
                let start = lx.start;
                self.spread_names.push(lx.name()?);
                let dirs = lx.skip_directives();
                let end = if dirs.0 == dirs.1 {
                    start + self.spread_names.last().unwrap().len()
                } else {
                    dirs.1 as usize
                };
                let code = 3 << 60 | op.sigs.intern(&op.src[start..end]) as u64;
                op.spreads.push(Spread { frag: NONE, dirs });
                return Ok((Sel::Spread(op.spreads.len() as u32 - 1), code));
            }
            let mut cond = None;
            if lx.is("on") {
                lx.bump();
                cond = Some(span(lx));
                lx.name()?;
            }
            let dirs = lx.skip_directives();
            let set = self.set(lx, op)?;
            let c = op.sigs.intern(cond.map_or("", |c| op.text(c))) as u64;
            let d = op.sigs.intern(op.text(dirs)) as u64;
            let code = 2 << 60 | self.cons(vec![c, d, op.set_sig[set as usize] as u64]) as u64;
            op.inlines.push(Inline { cond, dirs, set });
            return Ok((Sel::Inline(op.inlines.len() as u32 - 1), code));
        }
        let first = span(lx);
        let first_text = lx.name()?;
        let (alias, name_span, name_text) = if lx.tk == Tk::P(b':') {
            lx.bump();
            let ns = span(lx);
            let nt = lx.name()?;
            (Some(first), ns, nt)
        } else {
            (None, first, first_text)
        };
        let args = if lx.tk == Tk::P(b'(') {
            lx.group_span()
        } else {
            (0, 0)
        };
        let dirs = lx.skip_directives();
        let set = if lx.tk == Tk::P(b'{') {
            self.set(lx, op)?
        } else {
            NONE
        };
        let key = op.keys.intern(first_text);
        let end = [name_span, args, dirs]
            .iter()
            .filter(|s| s.0 != s.1)
            .map(|s| s.1)
            .max()
            .unwrap_or(name_span.1);
        let sig = op.sigs.intern(&op.src[first.0 as usize..end as usize]);
        let name = self.schema.names.get(name_text).unwrap_or(NONE);
        let sub = if set == NONE {
            u64::MAX
        } else {
            op.set_sig[set as usize] as u64
        };
        let full = self.cons(vec![1 << 60 | sig as u64, sub]);
        op.fields.push(Field {
            name,
            key,
            alias,
            name_span,
            args,
            dirs,
            set,
            sig,
            full,
        });
        Ok((
            Sel::Field(op.fields.len() as u32 - 1),
            1 << 60 | full as u64,
        ))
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
