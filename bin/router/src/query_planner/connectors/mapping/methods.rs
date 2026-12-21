use std::cmp::Ordering;
use std::fmt::{self, Write};

use base64::{engine::general_purpose as b64, Engine as _};
use heck::ToLowerCamelCase;
use serde_json::{json, Map, Number, Value};

use super::eval::{Eval, Scope};
use super::{Expr, Head, Method};

struct MappingString<'a, 'b> {
    eval: &'a mut Eval<'b>,
    text: String,
}

impl Write for MappingString<'_, '_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.eval.spend(text.len()).ok_or(fmt::Error)?;
        self.text.push_str(text);
        Ok(())
    }
}

impl Eval<'_> {
    pub(super) fn method(
        &mut self,
        method: Method,
        args: Option<&[Expr]>,
        scope: Scope<'_>,
    ) -> Option<Value> {
        use Method::*;
        let data = scope.at;
        let fail = |eval: &mut Self| {
            eval.problems += 1;
            None
        };
        // ordered comparisons use the first argument at runtime, even though validation rejects extras.
        if matches!(method, Eq | Ne | Contains | In) && !method.accepts(args) {
            return fail(self);
        }
        let has_args = args.is_some();
        let args = args.unwrap_or_default();
        let arg = |eval: &mut Self| match args.first() {
            Some(first) => eval.expr(first, scope),
            None => fail(eval),
        };
        if has_args
            && matches!(
                method,
                First
                    | Last
                    | Size
                    | Entries
                    | Not
                    | KeysToCamelCase
                    | KeysToCamelCaseDeep
                    | Trim
                    | TrimStart
                    | TrimEnd
            )
        {
            return fail(self);
        }
        // methods that move already charged results return them directly.
        let output = match method {
            Echo => return arg(self),
            As => {
                let binding = match args.first() {
                    Some(Expr::Path(Head::Variable(name), steps, None))
                        if steps.is_empty() && args.len() <= 2 =>
                    {
                        Some(name)
                    }
                    _ => None,
                };
                if let Some(name) = binding {
                    let value = match args.get(1) {
                        Some(expr) => self.expr(expr, scope),
                        None => self.copy(data),
                    };
                    if let Some(value) = value {
                        self.bind_local(name.clone(), value);
                    }
                } else {
                    fail(self);
                }
                return self.copy(data);
            }
            Map => {
                let Some(expr) = args.first() else {
                    return fail(self);
                };
                if let Value::Array(items) = data {
                    return self.array(items, |eval, item| eval.expr(expr, scope.at(item)));
                }
                return self.container(|eval| Some(Value::Array(vec![eval.expr(expr, scope)?])));
            }
            Filter | Find => {
                let Some(expr) = args.first() else {
                    return fail(self);
                };
                if method != Find {
                    self.spend(size_of::<Value>())?;
                }
                let mut output = Vec::new();
                let mut invalid = false;
                let array = data.as_array();
                for item in array.map_or_else(|| std::slice::from_ref(data), Vec::as_slice) {
                    let result = self.expr(expr, scope.at(item));
                    if self.remaining == 0 {
                        return None;
                    }
                    match result {
                        Some(Value::Bool(true)) if method == Find => return self.copy(item),
                        Some(Value::Bool(true)) => output.push(self.copy(item)?),
                        Some(Value::Bool(false)) => {}
                        value => {
                            // predicate must be a boolean
                            if value.is_some() || array.is_some() {
                                self.problems += 1;
                            }
                            if method == Find {
                                return None;
                            }
                            invalid = true;
                        }
                    }
                }
                return (!invalid && method != Find).then_some(Value::Array(output));
            }
            Match => {
                // apollo ignores singleton arms; use [@, value] for a fallback.
                for pair in args {
                    let Expr::Array(pair) = pair else {
                        continue;
                    };
                    let [pattern, value] = pair.as_slice() else {
                        continue;
                    };
                    if self.expr(pattern, scope).as_ref() == Some(data) {
                        return self.expr(value, scope);
                    }
                }
                fail(self)
            }
            First | Last => match data {
                Value::Array(values) => if method == First {
                    values.first()
                } else {
                    values.last()
                }
                .cloned(),
                Value::String(text) => if method == First {
                    text.chars().next()
                } else {
                    text.chars().next_back()
                }
                .map(|ch| Value::from(ch.to_string())),
                _ => {
                    fail(self);
                    Some(data.clone())
                }
            },
            Slice => {
                let length = match data {
                    Value::String(text) => text.chars().count(),
                    Value::Array(items) => items.len(),
                    _ => return fail(self),
                } as i64;
                let mut bound = |n, default| {
                    args.get(n)
                        .and_then(|arg| self.expr(arg, scope))
                        .and_then(|value| value.as_i64())
                        .unwrap_or(default)
                        .clamp(0, length) as usize
                };
                let start = bound(0, 0);
                let end = bound(1, length).max(start);
                match data {
                    Value::String(text) => Some(Value::String(
                        text.chars().skip(start).take(end - start).collect(),
                    )),
                    Value::Array(items) => Some(Value::Array(items[start..end].to_vec())),
                    _ => unreachable!(),
                }
            }
            Size => Some(Value::from(match data {
                Value::Array(items) => items.len(),
                Value::String(text) => text.chars().count(),
                Value::Object(fields) => fields.len(),
                _ => return fail(self),
            })),
            Entries => {
                let Some(fields) = data.as_object() else {
                    return fail(self);
                };
                Some(Value::Array(
                    fields
                        .iter()
                        .map(|(key, value)| json!({"key": key, "value": value}))
                        .collect(),
                ))
            }
            Get => {
                let key = arg(self)?;
                let index = |len: usize| {
                    key.as_i64().and_then(|index| {
                        let index = if index < 0 { len as i64 + index } else { index };
                        usize::try_from(index).ok()
                    })
                };
                let result = match data {
                    Value::Array(values) => {
                        index(values.len()).and_then(|i| values.get(i)).cloned()
                    }
                    Value::String(text) => index(text.chars().count())
                        .and_then(|i| text.chars().nth(i))
                        .map(|ch| Value::String(ch.to_string())),
                    Value::Object(fields) => key.as_str().and_then(|key| fields.get(key)).cloned(),
                    _ => return fail(self),
                };
                result.or_else(|| fail(self))
            }
            JoinNotNull => {
                let separator = arg(self)?;
                let Some(separator) = separator.as_str() else {
                    return fail(self);
                };
                let items = data
                    .as_array()
                    .map_or_else(|| std::slice::from_ref(data), Vec::as_slice);
                self.spend(size_of::<Value>())?;
                let mut output = MappingString {
                    eval: self,
                    text: String::new(),
                };
                for (index, item) in items.iter().filter(|item| !item.is_null()).enumerate() {
                    if index != 0 {
                        output.write_str(separator).ok()?;
                    }
                    match item {
                        Value::String(text) => output.write_str(text).ok()?,
                        Value::Number(_) | Value::Bool(_) => write!(output, "{item}").ok()?,
                        _ => return fail(self),
                    }
                }
                return Some(Value::String(output.text));
            }
            Eq | Ne => Some(Value::Bool(equal(data, &arg(self)?) == (method == Eq))),
            Gt | Gte | Lt | Lte => {
                let other = arg(self)?;
                let ordering = match (data, &other) {
                    (Value::Number(left), Value::Number(right)) => {
                        left.as_f64()?.partial_cmp(&right.as_f64()?)
                    }
                    (Value::String(left), Value::String(right)) => Some(left.cmp(right)),
                    _ => return fail(self),
                }?;
                Some(Value::Bool(match method {
                    Gt => ordering == Ordering::Greater,
                    Gte => ordering != Ordering::Less,
                    Lt => ordering == Ordering::Less,
                    Lte => ordering != Ordering::Greater,
                    _ => unreachable!(),
                }))
            }
            Not => data
                .as_bool()
                .map(|b| Value::Bool(!b))
                .or_else(|| fail(self)),
            And | Or => {
                let Some(mut result) = data.as_bool() else {
                    return fail(self);
                };
                if !has_args {
                    return fail(self);
                }
                for expr in args {
                    if result == (method == Or) {
                        break;
                    }
                    if let Some(value) = self.expr(expr, scope)?.as_bool() {
                        result = value;
                    } else {
                        fail(self);
                    }
                }
                Some(Value::Bool(result))
            }
            Contains | In => {
                let value = arg(self)?;
                let (haystack, needle) = if method == Contains {
                    (data, &value)
                } else {
                    (&value, data)
                };
                let Some(haystack) = haystack.as_array() else {
                    return fail(self);
                };
                Some(Value::Bool(haystack.iter().any(|item| equal(item, needle))))
            }
            Add | Sub | Mul | Div | Mod => {
                let Value::Number(mut result) = data.clone() else {
                    return fail(self);
                };
                if !has_args {
                    return fail(self);
                }
                for expr in args {
                    let Some(Value::Number(value)) = self.expr(expr, scope) else {
                        return fail(self);
                    };
                    let next = if method == Div || result.is_f64() || value.is_f64() {
                        let (a, b) = (result.as_f64()?, value.as_f64()?);
                        Number::from_f64(match method {
                            Add => a + b,
                            Sub => a - b,
                            Mul => a * b,
                            Div => a / b,
                            Mod => a % b,
                            _ => unreachable!(),
                        })
                    } else if let (Some(a), Some(b)) = (result.as_i64(), value.as_i64()) {
                        match method {
                            Add => a.checked_add(b),
                            Sub => a.checked_sub(b),
                            Mul => a.checked_mul(b),
                            Mod => a.checked_rem(b),
                            _ => unreachable!(),
                        }
                        .map(Number::from)
                    } else {
                        None
                    };
                    let Some(next) = next else {
                        return fail(self);
                    };
                    result = next;
                }
                Some(Value::from(result))
            }
            ToString => {
                if !args.is_empty() {
                    return fail(self);
                }
                scalar_string(data)
                    .ok()
                    .map(Value::from)
                    .or_else(|| fail(self))
            }
            ParseInt => {
                if args.len() > 1 {
                    return fail(self);
                }
                let radix = if let Some(arg) = args.first() {
                    let value = self.expr(arg, scope)?;
                    let Some(radix @ 2..=36) = value.as_u64() else {
                        return fail(self);
                    };
                    radix as u32
                } else {
                    10
                };
                let number;
                let text = match data {
                    Value::String(text) => text,
                    Value::Number(value) => {
                        // the cast truncates and saturates before the digits are read in the requested base.
                        number = match value.as_i64() {
                            Some(n) => n,
                            None => value.as_f64()? as i64,
                        }
                        .to_string();
                        &number
                    }
                    _ => return fail(self),
                };
                i64::from_str_radix(text, radix)
                    .ok()
                    .map(Value::from)
                    .or_else(|| fail(self))
            }
            JsonParse | JsonStringify | Encode | Decode => {
                let name;
                let codec = match (method, args) {
                    (JsonParse | JsonStringify, []) if !has_args => "json",
                    (Encode | Decode, [expr]) => {
                        name = self.expr(expr, scope)?;
                        let Some(codec) = name.as_str() else {
                            return fail(self);
                        };
                        codec
                    }
                    _ => return fail(self),
                };
                if matches!(method, Encode | JsonStringify) && codec == "json" {
                    self.spend(size_of::<Value>())?;
                    let mut output = MappingString {
                        eval: self,
                        text: String::new(),
                    };
                    write!(output, "{data}").ok()?;
                    return Some(Value::String(output.text));
                }
                let Some(text) = data.as_str() else {
                    return fail(self);
                };
                match (method, codec) {
                    (JsonParse | Decode, "json") => serde_json::from_str(text).ok(),
                    (Encode, "base64") => Some(Value::String(b64::STANDARD.encode(text))),
                    (Encode, "base64url") => Some(Value::String(b64::URL_SAFE_NO_PAD.encode(text))),
                    (Decode, "base64" | "base64url") => decode_base64(text).map(Value::String),
                    _ => None,
                }
                .or_else(|| fail(self))
            }
            KeysToCamelCase | KeysToCamelCaseDeep => {
                if !data.is_object() {
                    return fail(self);
                }
                Some(self.camel_case_keys(data, method == KeysToCamelCaseDeep))
            }
            Split => {
                let separator = arg(self)?;
                let Some(separator) = separator.as_str() else {
                    return fail(self);
                };
                let mut limit = usize::MAX;
                if let Some(value) = args.get(1).and_then(|expr| self.expr(expr, scope)) {
                    let Some(n) = value.as_u64() else {
                        return fail(self);
                    };
                    limit = usize::try_from(n).unwrap_or(usize::MAX);
                }
                if args.len() > 2 {
                    return fail(self);
                }
                let Some(text) = data.as_str() else {
                    return fail(self);
                };
                self.spend(size_of::<Value>())?;
                let mut parts = Vec::new();
                if separator.is_empty() {
                    for ch in text.chars().take(limit) {
                        self.spend(size_of::<Value>() + ch.len_utf8())?;
                        parts.push(Value::String(ch.to_string()));
                    }
                } else {
                    for part in text.split(separator).take(limit) {
                        self.spend(size_of::<Value>() + part.len())?;
                        parts.push(Value::from(part));
                    }
                }
                return Some(Value::Array(parts));
            }
            Trim | TrimStart | TrimEnd => {
                let Some(text) = data.as_str() else {
                    return fail(self);
                };
                Some(Value::from(match method {
                    Trim => text.trim(),
                    TrimStart => text.trim_start(),
                    TrimEnd => text.trim_end(),
                    _ => unreachable!(),
                }))
            }
            WithError | WithWarning => {
                let [expr] = args else {
                    return fail(self);
                };
                // the message isn't reported to clients, it only counts as a problem
                self.expr(expr, scope);
                self.problems += 1;
                return self.copy(data);
            }
        }?;
        self.charge(&output, 0)?;
        Some(output)
    }

    fn camel_case_keys(&mut self, input: &Value, deep: bool) -> Value {
        match input {
            Value::Object(fields) => {
                let mut result = Map::new();
                for (key, value) in fields {
                    let normalized = key.to_lower_camel_case();
                    let value = if deep {
                        self.camel_case_keys(value, true)
                    } else {
                        value.clone()
                    };
                    if result.insert(normalized, value).is_some() {
                        // key collision after camel case conversion
                        self.problems += 1;
                    }
                }
                Value::Object(result)
            }
            Value::Array(items) if deep => Value::Array(
                items
                    .iter()
                    .map(|item| self.camel_case_keys(item, true))
                    .collect(),
            ),
            _ => input.clone(),
        }
    }
}

fn decode_base64(text: &str) -> Option<String> {
    let mut input = std::borrow::Cow::Borrowed(text);
    if text.bytes().any(|b| b.is_ascii_whitespace()) {
        input.to_mut().retain(|ch| !ch.is_ascii_whitespace());
    }
    // both codecs accept either alphabet and optional padding
    let engine = if input.contains(['-', '_']) {
        b64::URL_SAFE_PAD_INDIFFERENT
    } else {
        b64::STANDARD_PAD_INDIFFERENT
    };
    String::from_utf8(engine.decode(input.as_bytes()).ok()?).ok()
}

fn equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => left.as_f64() == right.as_f64(),
        _ => left == right,
    }
}

/// Converts a JSON scalar to template text, treating null as an empty string.
pub(crate) fn scalar_string(input: &Value) -> Result<String, &'static str> {
    match input {
        Value::Null => Ok(String::new()),
        Value::String(text) => Ok(text.clone()),
        Value::Number(_) | Value::Bool(_) => Ok(input.to_string()),
        _ => Err("template expressions must return a scalar"),
    }
}
