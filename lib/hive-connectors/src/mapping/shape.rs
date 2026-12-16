use std::collections::BTreeSet;

use indexmap::IndexMap;

use serde_json::Value;

use super::{Coalesce, Expr, Head, Member, Method, Selection, Step};

/// The statically known part of the JSON result. `Unknown` never implies additional
/// object fields. An unknown input collection is typed against the schema during expansion.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OutputShape {
    /// The result depends on an input of unknown shape.
    Unknown,
    /// The selection produces no value.
    Missing,
    /// The result is JSON null.
    Null,
    /// The result is a boolean.
    Boolean,
    /// The result is an integer.
    Integer,
    /// The result is a number that need not be integral.
    Number,
    /// The result is a string whose value is unknown.
    Text,
    /// The result is a known string.
    StringLiteral(String),
    /// An array with the given item shape.
    Array(Box<Self>),
    /// An object with the given field shapes.
    Object(IndexMap<String, Self>),
    /// The possible shapes of alternative results.
    OneOf(Vec<Self>),
}

/// The properties read from a named Connector variable, without its `$` prefix.
/// An empty path reads the whole variable; dynamic reads stop at the known prefix.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct VariablePath {
    /// The variable name without the leading `$`.
    pub variable: String,
    /// The statically known property names, starting at the variable.
    pub path: Vec<String>,
}

impl VariablePath {
    /// Identifies reads of all request or response headers without a specific header name.
    pub(crate) fn unnamed_header_namespace(&self) -> Option<&'static str> {
        match (self.variable.as_str(), self.path.as_slice()) {
            ("request", [key]) if key == "headers" => Some("request"),
            ("response", [key]) if key == "headers" => Some("response"),
            _ => None,
        }
    }
}

impl Selection {
    /// Analyzes selected output fields, list methods, and distinct `->match` branches.
    /// Returns [`OutputShape::Unknown`] if the analysis exceeds its node or depth budget.
    pub fn output_shape(&self) -> OutputShape {
        self.shape_with_variables(Vec::new(), false).0
    }

    /// Collects the paths that this selection may read from its external variables.
    pub fn variable_paths(&self) -> BTreeSet<VariablePath> {
        self.reads(ReadMode::Dependencies).paths
    }

    pub(crate) fn selection_inputs(&self) -> BTreeSet<VariablePath> {
        self.reads(ReadMode::Selection).paths
    }

    pub(crate) fn expression_inputs(
        &self,
        early: bool,
    ) -> Result<impl Iterator<Item = (VariablePath, bool)>, String> {
        let reads = self.reads(ReadMode::Expression { early });
        if let Some(reason) = reads.invalid_method {
            return Err(reason);
        }
        Ok(reads.paths.into_iter().map(move |path| {
            let indexed = reads.indexed.contains(&path);
            (path, indexed)
        }))
    }

    pub(crate) fn shape_with_variables(
        &self,
        variables: Vec<(String, OutputShape)>,
        early: bool,
    ) -> (OutputShape, Option<&'static str>) {
        // v0.1 and v0.2 do not infer method results
        if early
            && matches!(&self.0, Expr::Path(_, steps, None) if steps.iter().any(|s| matches!(s, Step::Method(..))))
        {
            return (Unknown, None);
        }
        let mut state = Shapes {
            invalid_method: None,
            bindings: variables,
            remaining: 10_000,
            selection_depth: 0,
        };
        let result = shape(&self.0, &Unknown, &Unknown, &mut state);
        let output = if state.remaining == 0 {
            Unknown
        } else {
            result
        };
        (output, state.invalid_method)
    }

    pub(crate) fn maps_from_variable(&self, path: &[String]) -> bool {
        fn external(expr: &Expr, path: &[String], inherited: bool) -> bool {
            let (fields, source) = match expr {
                Expr::Fields(fields) | Expr::Object(fields) | Expr::LegacyObject(fields) => {
                    (fields, inherited)
                }
                Expr::Path(head, steps, children) => {
                    let mut source = match head {
                        Head::Variable(name) => {
                            EXTERNAL_VARIABLES.contains(&name.as_str()) || inherited
                        }
                        Head::Expression(inner) | Head::Literal(inner) => {
                            external(inner, &[], inherited)
                        }
                        _ => inherited,
                    };
                    for step in steps {
                        match step {
                            Step::Key(_)
                            | Step::Optional
                            | Step::Method(Method::First | Method::As, _) => {}
                            Step::Method(Method::Echo, Some(args)) => {
                                source = args.first().is_some_and(|arg| external(arg, &[], source));
                            }
                            _ => source = false,
                        }
                    }
                    let Some(fields) = children else {
                        return source;
                    };
                    (fields, source)
                }
                _ => return false,
            };
            let Some((name, rest)) = path.split_first() else {
                return false;
            };
            fields.iter().any(|member| match &member.name {
                Some(key) => key == name && external(&member.value, rest, source),
                None => external(&member.value, path, source),
            })
        }
        external(&self.0, path, false)
    }

    pub(crate) fn legacy_shape(&self) -> OutputShape {
        // legacy selection groups come from syntax, not the result of a method or literal
        fn group(expr: &Expr) -> OutputShape {
            let (Expr::Fields(members) | Expr::Path(_, _, Some(members))) = expr else {
                return Unknown;
            };
            let mut result = Object(IndexMap::new());
            let mut remaining = 10_000;
            for member in members {
                let child = group(&member.value);
                let fragment = match &member.name {
                    Some(name) => Object(IndexMap::from([(name.clone(), child)])),
                    None => child,
                };
                result = merge_shape(result, fragment, &mut remaining);
            }
            result
        }
        group(&self.0)
    }

    pub(crate) fn has_group(&self) -> bool {
        matches!(
            self.0,
            Expr::Fields(_) | Expr::Object(_) | Expr::Path(_, _, Some(_))
        )
    }

    pub(crate) fn is_empty(&self) -> bool {
        matches!(&self.0, Expr::Fields(fields) if fields.is_empty())
    }

    fn reads(&self, mode: ReadMode) -> Reads {
        let mut reads = Reads {
            mode,
            ..Reads::default()
        };
        // the implicit response body has no variable name
        let root = (mode != ReadMode::Dependencies).then(|| VariablePath {
            variable: String::new(),
            path: Vec::new(),
        });
        let result = reads.expr(&self.0, &root, &root);
        reads.record(result);
        while let Some(observed) = reads.observed.pop_last() {
            let read_more = reads
                .paths
                .range(observed.clone()..)
                .next()
                .is_some_and(|path| {
                    path.variable == observed.variable && path.path.starts_with(&observed.path)
                });
            if !read_more {
                reads.paths.insert(observed);
            }
        }
        reads
    }
}

use OutputShape::*;

const EXTERNAL_VARIABLES: &[&str] = &[
    "args", "batch", "config", "context", "env", "request", "response", "status", "this",
];

struct Shapes {
    invalid_method: Option<&'static str>,
    bindings: Vec<(String, OutputShape)>,
    remaining: usize,
    selection_depth: usize,
}

impl OutputShape {
    // count the expanded tree, not just the syntax that produced it
    pub(crate) fn charge(&self, remaining: &mut usize, depth: usize) -> bool {
        if depth > super::MAX_DEPTH || *remaining == 0 {
            *remaining = 0;
            return false;
        }
        *remaining -= 1;
        match self {
            Object(fields) => fields
                .values()
                .all(|item| item.charge(remaining, depth + 1)),
            Array(item) => item.charge(remaining, depth + 1),
            OneOf(items) => items.iter().all(|item| item.charge(remaining, depth + 1)),
            _ => true,
        }
    }

    fn alternatives(shapes: impl IntoIterator<Item = Self>) -> Self {
        let mut alternatives = Vec::new();
        for shape in shapes {
            match shape {
                OneOf(items) => {
                    for shape in items {
                        if !alternatives.contains(&shape) {
                            alternatives.push(shape);
                        }
                    }
                }
                shape if !alternatives.contains(&shape) => alternatives.push(shape),
                _ => {}
            }
        }
        match alternatives.len() {
            0 => Missing,
            1 => alternatives.pop().unwrap(),
            _ => OneOf(alternatives),
        }
    }

    fn key(&self, key: &str) -> Self {
        match self {
            Object(fields) => fields.get(key).cloned().unwrap_or(Missing),
            Array(item) => Array(Box::new(item.key(key))),
            OneOf(shapes) => Self::alternatives(shapes.iter().map(|shape| shape.key(key))),
            Unknown => Unknown,
            _ => Missing,
        }
    }

    fn item(&self) -> &Self {
        if let Array(item) = self {
            item
        } else {
            self
        }
    }
}

fn shape(expr: &Expr, at: &OutputShape, dollar: &OutputShape, locals: &mut Shapes) -> OutputShape {
    if locals.remaining == 0 {
        return Unknown;
    }
    let output = match expr {
        Expr::Literal(value) => match value {
            Value::Null => Null,
            Value::Bool(_) => Boolean,
            Value::Number(number) if number.is_f64() => Number,
            Value::Number(_) => Integer,
            Value::String(text) => StringLiteral(text.clone()),
            _ => unreachable!("compound literals are parsed into expressions"),
        },
        Expr::Array(items) => Array(Box::new(OutputShape::alternatives(
            items.iter().map(|item| shape(item, at, dollar, locals)),
        ))),
        Expr::Fields(fields) => selection_shape(fields, at, locals),
        Expr::Object(fields) | Expr::LegacyObject(fields) => {
            object_shape(fields, at, dollar, locals)
        }
        Expr::Coalesce(op, items) => {
            let mut result = Vec::new();
            for (index, item) in items.iter().enumerate() {
                let found = shape(item, at, dollar, locals);
                let final_operand = index + 1 == items.len();
                match found {
                    Missing if !final_operand => continue,
                    Null if !final_operand && *op == Coalesce::Null => continue,
                    Unknown | OneOf(_) => result.push(found),
                    shape => {
                        result.push(shape);
                        break;
                    }
                }
            }
            OutputShape::alternatives(result)
        }
        Expr::Path(head, steps, fields) => {
            let start = locals.bindings.len();
            let mut result = match head {
                Head::At => at.clone(),
                Head::Dollar => dollar.clone(),
                Head::Key(key) => dollar.key(key),
                Head::Variable(name) => locals
                    .bindings
                    .iter()
                    .rev()
                    .find(|(var, _)| var == name)
                    .map(|(_, value)| value.clone())
                    .unwrap_or(Unknown),
                Head::Literal(expr) | Head::Expression(expr) => shape(expr, at, dollar, locals),
            };
            for step in steps {
                result = match step {
                    Step::Key(key) => result.key(key),
                    Step::Optional if result == Null => Missing,
                    Step::Optional => result,
                    Step::Method(Method::As, args) => {
                        if let Some(Expr::Path(Head::Variable(name), steps, None)) =
                            args.as_deref().and_then(|args| args.first())
                        {
                            if steps.is_empty() {
                                let assigned =
                                    args.as_deref().and_then(|args| args.get(1)).map_or_else(
                                        || result.clone(),
                                        |expr| shape(expr, &result, dollar, locals),
                                    );
                                locals.bindings.push((name.clone(), assigned));
                            }
                        }
                        result
                    }
                    Step::Method(method, args) => method_shape(
                        *method,
                        args.as_deref().unwrap_or_default(),
                        result,
                        dollar,
                        locals,
                    ),
                    Step::UnknownMethod(_, _) => Unknown,
                };
                if !result.charge(&mut locals.remaining, 0) {
                    break;
                }
            }
            if let Some(fields) = fields {
                result = selection_shape(fields, &result, locals);
            }
            locals.bindings.truncate(start);
            result
        }
    };
    if output.charge(&mut locals.remaining, 0) {
        output
    } else {
        Unknown
    }
}

fn selection_shape(fields: &[Member], at: &OutputShape, locals: &mut Shapes) -> OutputShape {
    if locals.remaining == 0 || locals.selection_depth >= super::MAX_DEPTH {
        locals.remaining = 0;
        return Unknown;
    }
    locals.selection_depth += 1;
    let output = match at {
        Array(item) => Array(Box::new(selection_shape(fields, item, locals))),
        OneOf(shapes) => {
            OutputShape::alternatives(shapes.iter().map(|at| selection_shape(fields, at, locals)))
        }
        Missing => Missing,
        _ => object_shape(fields, at, at, locals),
    };
    locals.selection_depth -= 1;
    output
}

fn object_shape(
    fields: &[Member],
    at: &OutputShape,
    dollar: &OutputShape,
    locals: &mut Shapes,
) -> OutputShape {
    let mut result = Object(IndexMap::new());
    for member in fields {
        let value = shape(&member.value, at, dollar, locals);
        let fragment = match &member.name {
            Some(key) if value != Missing => Object(IndexMap::from([(key.clone(), value)])),
            Some(_) => continue,
            None => value,
        };
        result = merge_shape(result, fragment, &mut locals.remaining);
        if locals.remaining == 0 {
            return Unknown;
        }
    }
    result
}

fn merge_shape(left: OutputShape, right: OutputShape, remaining: &mut usize) -> OutputShape {
    match (left, right) {
        (Null, _) | (_, Null) => Null,
        (left, Missing) | (Missing, left) | (left, Unknown) | (Unknown, left) => left,
        (OneOf(a), OneOf(b)) if a.len().saturating_mul(b.len()) > 64 => {
            // shortcut: drop coverage above 64 combinations, preserve common fields if real mappings hit the cap.
            Unknown
        }
        (OneOf(items), right) => OutputShape::alternatives(items.into_iter().map(|item| {
            if right.charge(remaining, 0) {
                merge_shape(item, right.clone(), remaining)
            } else {
                Unknown
            }
        })),
        (left, OneOf(items)) => OutputShape::alternatives(items.into_iter().map(|item| {
            if left.charge(remaining, 0) {
                merge_shape(left.clone(), item, remaining)
            } else {
                Unknown
            }
        })),
        (Object(mut a), Object(b)) => {
            for (key, value) in b {
                let slot = a.entry(key).or_insert(Missing);
                *slot = merge_shape(std::mem::replace(slot, Missing), value, remaining);
            }
            Object(a)
        }
        (Array(a), Array(b)) => Array(Box::new(merge_shape(*a, *b, remaining))),
        (_, right) => right,
    }
}

fn method_shape(
    method: Method,
    args: &[Expr],
    at: OutputShape,
    dollar: &OutputShape,
    locals: &mut Shapes,
) -> OutputShape {
    use Method::*;
    match method {
        Echo => args
            .first()
            .map_or(Missing, |expr| shape(expr, &at, dollar, locals)),
        Match => OutputShape::alternatives(args.iter().filter_map(|pair| {
            let Expr::Array(pair) = pair else {
                return None;
            };
            let [_, value] = pair.as_slice() else {
                return None;
            };
            Some(shape(value, &at, dollar, locals))
        })),
        Map => args.first().map_or(Missing, |expr| {
            Array(Box::new(shape(expr, at.item(), dollar, locals)))
        }),
        Filter => Array(Box::new(at.item().clone())),
        Find | First | Last => match at {
            OneOf(items) => OutputShape::alternatives(
                items
                    .into_iter()
                    .map(|item| method_shape(method, args, item, dollar, locals)),
            ),
            Array(inner) => *inner,
            StringLiteral(value) if method != Find => {
                let ch = if method == First {
                    value.chars().next()
                } else {
                    value.chars().next_back()
                };
                ch.map_or(Missing, |ch| StringLiteral(ch.to_string()))
            }
            other => other,
        },
        Get => match (&at, args.first()) {
            (Object(fields), Some(Expr::Literal(Value::String(key)))) => {
                fields.get(key).cloned().unwrap_or(Missing)
            }
            (Array(item), _) => *item.clone(),
            (Text | StringLiteral(_), _) => Text,
            _ => Unknown,
        },
        Slice if matches!(at, StringLiteral(_)) => Text,
        Slice | WithError | WithWarning => at,
        As => unreachable!("handled by the path evaluator"),
        Size | ParseInt => Integer,
        Entries => Array(Box::new(Object(IndexMap::from([
            ("key".into(), Text),
            ("value".into(), Unknown),
        ])))),
        Eq | Ne | Gt | Gte | Lt | Lte | In | Contains if !method.accepts(Some(args)) => {
            locals.invalid_method.get_or_insert(method.into());
            Missing
        }
        Eq | Ne | Gt | Gte | Lt | Lte | Not | And | Or | In | Contains => Boolean,
        Add | Sub | Mul | Mod
            if at == Integer
                && args
                    .iter()
                    .all(|arg| shape(arg, &at, dollar, locals) == Integer) =>
        {
            Integer
        }
        Add | Sub | Mul | Div | Mod => Number,
        JsonParse | JsonStringify | Encode | Decode if !method.accepts(Some(args)) => Missing,
        ToString | JsonStringify | Encode | Trim | TrimStart | TrimEnd | JoinNotNull => Text,
        Decode => match args {
            [Expr::Literal(Value::String(name))] if name != "json" => Text,
            _ => Unknown,
        },
        Split => Array(Box::new(Text)),
        KeysToCamelCase | KeysToCamelCaseDeep => camel_shape(at, method == KeysToCamelCaseDeep),
        JsonParse => Unknown,
    }
}

fn camel_shape(shape: OutputShape, deep: bool) -> OutputShape {
    use heck::ToLowerCamelCase;
    match shape {
        Object(fields) => {
            let mut normalized = IndexMap::new();
            for (key, value) in fields {
                normalized
                    .entry(key.to_lower_camel_case())
                    .and_modify(|shape| *shape = Unknown)
                    .or_insert_with(|| {
                        if deep {
                            camel_shape(value, deep)
                        } else {
                            value
                        }
                    });
            }
            Object(normalized)
        }
        Array(item) if deep => Array(Box::new(camel_shape(*item, deep))),
        OneOf(shapes) => {
            OutputShape::alternatives(shapes.into_iter().map(|shape| camel_shape(shape, deep)))
        }
        other => other,
    }
}

impl Method {
    pub(super) fn accepts(self, args: Option<&[Expr]>) -> bool {
        use Method::*;
        let n = args.map_or(0, <[Expr]>::len);
        match self {
            First | Last | Size | Entries | Not | KeysToCamelCase | KeysToCamelCaseDeep | Trim
            | TrimStart | TrimEnd => args.is_none(),
            As => {
                matches!(args.and_then(|a| a.first()), Some(Expr::Path(Head::Variable(_), steps, None)) if steps.is_empty())
                    && n <= 2
            }
            ParseInt => n <= 1,
            ToString | JsonParse | JsonStringify => n == 0,
            Encode | Decode => match args {
                Some([Expr::Literal(value)]) => {
                    matches!(value.as_str(), Some("base64" | "base64url" | "json"))
                }
                Some([Expr::Path(..) | Expr::Coalesce(..)]) => true,
                _ => false,
            },
            Echo | Map => n > 0,
            Slice => true,
            Split => {
                (1..=2).contains(&n)
                    && !matches!(args.and_then(|a| a.first()), Some(Expr::Literal(value)) if !value.is_string())
            }
            Match | Add | Sub | Mul | Div | Mod | And | Or => args.is_some(),
            _ => n == 1,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ReadMode {
    #[default]
    Dependencies,
    Selection,
    Expression {
        early: bool,
    },
}

#[derive(Default)]
struct Reads {
    mode: ReadMode,
    invalid_method: Option<String>,
    indexed: BTreeSet<VariablePath>,
    paths: BTreeSet<VariablePath>,
    observed: BTreeSet<VariablePath>,
    locals: Vec<(String, Option<VariablePath>)>,
}

impl Reads {
    fn record(&mut self, path: Option<VariablePath>) {
        self.paths.extend(path);
    }

    fn expr(
        &mut self,
        expr: &Expr,
        at: &Option<VariablePath>,
        dollar: &Option<VariablePath>,
    ) -> Option<VariablePath> {
        match expr {
            Expr::Literal(_) => None,
            Expr::Coalesce(_, items) | Expr::Array(items) => {
                for item in items {
                    let path = self.expr(item, at, dollar);
                    self.record(path);
                }
                None
            }
            Expr::Fields(fields) | Expr::Object(fields) | Expr::LegacyObject(fields) => {
                let anchor = if matches!(expr, Expr::Fields(_)) {
                    at
                } else {
                    dollar
                };
                for field in fields {
                    let path = self.expr(&field.value, at, anchor);
                    self.record(path);
                }
                None
            }
            Expr::Path(head, steps, fields) => {
                let mut path = match head {
                    Head::At => at.clone(),
                    Head::Dollar => dollar.clone(),
                    Head::Variable(name) => self
                        .locals
                        .iter()
                        .rev()
                        .find(|(var, _)| var == name)
                        .map(|(_, path)| path.clone())
                        .unwrap_or_else(|| {
                            (self.mode != ReadMode::Dependencies
                                || EXTERNAL_VARIABLES.contains(&name.as_str()))
                            .then(|| VariablePath {
                                variable: name.clone(),
                                path: Vec::new(),
                            })
                        }),
                    Head::Key(key) => dollar.clone().map(|mut path| {
                        path.path.push(key.clone());
                        path
                    }),
                    Head::Expression(expr) | Head::Literal(expr) => self.expr(expr, at, dollar),
                };
                let start = self.locals.len();
                for step in steps {
                    match step {
                        Step::Key(key) => {
                            if let Some(path) = &mut path {
                                path.path.push(key.clone());
                            }
                        }
                        Step::Optional => {}
                        Step::Method(method, args) => {
                            if matches!(self.mode, ReadMode::Expression { early: false })
                                && self.invalid_method.is_none()
                                && !method.accepts(args.as_deref())
                            {
                                let name: &'static str = (*method).into();
                                self.invalid_method =
                                    Some(format!("invalid arguments for ->{name}"));
                            }
                            path = self.method(
                                Some(*method),
                                args.as_deref().unwrap_or_default(),
                                path,
                                dollar,
                            );
                        }
                        Step::UnknownMethod(name, args) => {
                            if matches!(self.mode, ReadMode::Expression { .. })
                                && self.invalid_method.is_none()
                            {
                                self.invalid_method = Some(format!("unknown method ->{name}"));
                            }
                            path = self.method(
                                None,
                                args.as_deref().unwrap_or_default(),
                                path,
                                dollar,
                            );
                        }
                    }
                }
                if let Some(fields) = fields {
                    self.observed.extend(path.clone());
                    for field in fields {
                        let dependency = self.expr(&field.value, &path, &path);
                        self.record(dependency);
                    }
                    path = None;
                }
                self.locals.truncate(start);
                path
            }
        }
    }

    fn method(
        &mut self,
        method: Option<Method>,
        args: &[Expr],
        path: Option<VariablePath>,
        dollar: &Option<VariablePath>,
    ) -> Option<VariablePath> {
        use Method::*;
        if let ReadMode::Expression { early } = self.mode {
            // fixed method results retain namespace restrictions but not the receiver shape
            if !early && method == Some(First) {
                self.indexed.extend(path.clone());
            }
            if (early && method != Some(As))
                || !matches!(
                    method,
                    Some(
                        As | Get
                            | First
                            | Last
                            | Slice
                            | Filter
                            | Find
                            | Map
                            | WithError
                            | WithWarning
                    )
                )
            {
                if let Some(receiver) = &path {
                    if EXTERNAL_VARIABLES.contains(&receiver.variable.as_str()) {
                        self.paths.insert(VariablePath {
                            variable: receiver.variable.clone(),
                            path: Vec::new(),
                        });
                    }
                }
                if !early && method == Some(Echo) {
                    return args.first().and_then(|arg| self.expr(arg, &path, dollar));
                }
                for arg in args {
                    let dependency = self.expr(arg, &path, dollar);
                    self.record(dependency);
                }
                return None;
            }
        }
        match (method, args) {
            (Some(As), [Expr::Path(Head::Variable(name), steps, None), tail @ ..])
                if steps.is_empty() =>
            {
                let assignment = tail
                    .first()
                    .map_or_else(|| path.clone(), |expr| self.expr(expr, &path, dollar));
                self.observed.extend(assignment.clone());
                self.locals.push((name.clone(), assignment));
                path
            }
            (Some(First), _) if self.mode == ReadMode::Selection => path.map(|mut path| {
                // the selection validator treats the first item as a field named 0
                path.path.push("0".into());
                path
            }),
            (Some(Get), [Expr::Literal(Value::String(key)), ..])
                if self.mode != ReadMode::Selection =>
            {
                path.map(|mut path| {
                    path.path.push(key.clone());
                    path
                })
            }
            (Some(Echo | Map), [arg, ..]) => {
                self.observed.extend(path.clone());
                self.expr(arg, &path, dollar)
            }
            (Some(Filter | Find), [arg, ..]) => {
                let predicate = self.expr(arg, &path, dollar);
                self.record(predicate);
                path
            }
            (Some(First | Last | As | WithError | WithWarning | Slice), _) => {
                for arg in args {
                    let dependence = self.expr(arg, &path, dollar);
                    self.record(dependence);
                }
                path
            }
            _ => {
                for arg in args {
                    let dependence = self.expr(arg, &path, dollar);
                    self.record(dependence);
                }
                self.record(path);
                None
            }
        }
    }
}
