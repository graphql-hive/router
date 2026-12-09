use std::cmp::Ordering;

use heck::ToLowerCamelCase;
use serde_json::{json, Map, Number, Value};

use super::eval::{Eval, InputPath, Scope};
use super::{Expr, Head, Method, ProblemKind};

pub(super) const EXTERNAL_VARIABLES: &[&str] = &[
    "args", "batch", "config", "context", "env", "request", "response", "status", "this",
];

impl Eval<'_> {
    pub(super) fn method(
        &mut self,
        method: Method,
        args: Option<&[Expr]>,
        scope: Scope<'_>,
    ) -> Option<Value> {
        use Method::*;
        let data = scope.at;
        let fail = |eval: &mut Self, reason| {
            eval.problem(
                ProblemKind::Mapping,
                format!("method ->{} {reason}", method.name()),
                scope.input_path,
            );
            None
        };
        let has_args = args.is_some();
        let args = args.unwrap_or_default();
        let arg = |eval: &mut Self| match args.first() {
            Some(first) => eval.expr(first, scope),
            None => fail(eval, "requires an argument"),
        };
        if has_args
            && matches!(
                method,
                First
                    | Last
                    | Size
                    | Entries
                    | Not
                    | JsonParse
                    | JsonStringify
                    | KeysToCamelCase
                    | KeysToCamelCaseDeep
                    | Trim
                    | TrimStart
                    | TrimEnd
            )
        {
            return fail(self, "does not take arguments");
        }
        match method {
            Echo => arg(self),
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
                        None => Some(data.clone()),
                    };
                    if let Some(value) = value {
                        self.bind_local(name.clone(), value);
                    }
                } else {
                    fail(
                        self,
                        "requires a local variable name and an optional binding expression",
                    );
                }
                Some(data.clone())
            }
            Map | Filter | Find => {
                let Some(expr) = args.first() else {
                    return fail(self, "requires an argument");
                };
                let mut output = Vec::new();
                let mut invalid = false;
                let array = data.as_array();
                for (i, item) in array
                    .map_or_else(|| std::slice::from_ref(data), Vec::as_slice)
                    .iter()
                    .enumerate()
                {
                    let path;
                    let input = if array.is_some() {
                        path = InputPath::Index(scope.input_path, i);
                        scope.at(item, &path)
                    } else {
                        scope
                    };
                    let start = self.problem_checkpoint();
                    let result = self.expr(expr, input);
                    if method == Map {
                        if array.is_some() {
                            self.prepend_output(start, i);
                            output.push(result.unwrap_or(Value::Null));
                        } else {
                            output.push(result?);
                        }
                    } else {
                        match result {
                            Some(Value::Bool(true)) if method == Find => return Some(item.clone()),
                            Some(Value::Bool(true)) => output.push(item.clone()),
                            Some(Value::Bool(false)) => {}
                            value => {
                                if value.is_some() || array.is_some() {
                                    self.problem(
                                        ProblemKind::Mapping,
                                        format!(
                                            "method ->{} requires a boolean predicate",
                                            method.name()
                                        ),
                                        input.input_path,
                                    );
                                }
                                if method == Find {
                                    return None;
                                }
                                invalid = true;
                            }
                        }
                    }
                }
                (!invalid && method != Find).then_some(Value::Array(output))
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
                fail(self, "did not match a [pattern, value] pair")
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
                    fail(self, "requires an array or a string");
                    Some(data.clone())
                }
            },
            Slice => {
                let length = match data {
                    Value::String(text) => text.len(),
                    Value::Array(items) => items.len(),
                    _ => return fail(self, "requires an array or a string"),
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
                    Value::String(text) if start == end => Some(Value::from("")),
                    Value::String(text) => text
                        .get(start..end)
                        .map(Value::from)
                        .or_else(|| fail(self, "cannot split a UTF-8 character")),
                    Value::Array(items) => Some(Value::Array(items[start..end].to_vec())),
                    _ => unreachable!(),
                }
            }
            Size => Some(Value::from(match data {
                Value::Array(items) => items.len(),
                Value::String(text) => text.len(),
                Value::Object(fields) => fields.len(),
                _ => return fail(self, "requires an array, string or object"),
            })),
            Entries => {
                let Some(fields) = data.as_object() else {
                    return fail(self, "requires an object");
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
                    Value::String(text) => index(text.len())
                        .and_then(|i| text.get(i..=i))
                        .map(Value::from),
                    Value::Object(fields) => key.as_str().and_then(|key| fields.get(key)).cloned(),
                    _ => return fail(self, "requires an array, string or object"),
                };
                result.or_else(|| fail(self, "index or key did not select a value"))
            }
            JoinNotNull => {
                let separator = arg(self)?;
                let Some(separator) = separator.as_str() else {
                    return fail(self, "requires a string separator");
                };
                let items = data
                    .as_array()
                    .map_or_else(|| std::slice::from_ref(data), Vec::as_slice);
                let mut strings = Vec::new();
                for item in items {
                    if !item.is_null() {
                        let Ok(text) = scalar_string(item) else {
                            return fail(self, "cannot join objects or arrays");
                        };
                        strings.push(text);
                    }
                }
                Some(Value::from(strings.join(separator)))
            }
            Eq | Ne => Some(Value::Bool(equal(data, &arg(self)?) == (method == Eq))),
            Gt | Gte | Lt | Lte => {
                let other = arg(self)?;
                let ordering = match (data, &other) {
                    (Value::Number(left), Value::Number(right)) => {
                        left.as_f64()?.partial_cmp(&right.as_f64()?)
                    }
                    (Value::String(left), Value::String(right)) => Some(left.cmp(right)),
                    _ => return fail(self, "can only compare two strings or two numbers"),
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
                .or_else(|| fail(self, "requires a boolean")),
            And | Or => {
                let Some(mut result) = data.as_bool() else {
                    return fail(self, "requires a boolean");
                };
                if !has_args {
                    return fail(self, "requires arguments");
                }
                for expr in args {
                    if result == (method == Or) {
                        break;
                    }
                    if let Some(value) = self.expr(expr, scope)?.as_bool() {
                        result = value;
                    } else {
                        fail(self, "requires boolean arguments");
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
                    return fail(self, "requires an array to search");
                };
                Some(Value::Bool(haystack.iter().any(|item| equal(item, needle))))
            }
            Add | Sub | Mul | Div | Mod => {
                let Value::Number(mut result) = data.clone() else {
                    return fail(self, "requires a number");
                };
                if !has_args {
                    return fail(self, "requires arguments");
                }
                for expr in args {
                    let Some(Value::Number(value)) = self.expr(expr, scope) else {
                        return fail(self, "requires numeric arguments");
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
                        return fail(self, "arithmetic result is not representable");
                    };
                    result = next;
                }
                Some(Value::from(result))
            }
            ToString => {
                if !args.is_empty() {
                    return fail(self, "does not take arguments");
                }
                scalar_string(data)
                    .ok()
                    .map(Value::from)
                    .or_else(|| fail(self, "cannot convert objects or arrays to strings"))
            }
            ParseInt => {
                if args.len() > 1 {
                    return fail(self, "accepts only one argument");
                }
                let radix = if let Some(arg) = args.first() {
                    let value = self.expr(arg, scope)?;
                    let Some(radix @ 2..=36) = value.as_u64() else {
                        return fail(self, "radix must be an integer between 2 and 36");
                    };
                    radix as u32
                } else {
                    10
                };
                let number;
                let text = match data {
                    Value::String(text) => text,
                    Value::Number(value) => {
                        number = value.as_i64().map_or_else(
                            || value.as_f64().unwrap().trunc().to_string(),
                            |n| n.to_string(),
                        );
                        &number
                    }
                    _ => return fail(self, "requires a string or number"),
                };
                i64::from_str_radix(text, radix)
                    .ok()
                    .map(Value::from)
                    .or_else(|| fail(self, "cannot parse integer"))
            }
            JsonParse => data
                .as_str()
                .and_then(|text| serde_json::from_str(text).ok())
                .or_else(|| fail(self, "requires valid JSON text")),
            JsonStringify => Some(Value::from(data.to_string())),
            KeysToCamelCase | KeysToCamelCaseDeep => {
                if !data.is_object() {
                    return fail(self, "requires an object");
                }
                Some(self.camel_case_keys(data, method == KeysToCamelCaseDeep, scope.input_path))
            }
            Split => {
                let separator = arg(self)?;
                let Some(separator) = separator.as_str() else {
                    return fail(self, "requires a string separator");
                };
                let mut limit = usize::MAX;
                if let Some(value) = args.get(1).and_then(|expr| self.expr(expr, scope)) {
                    let Some(n) = value.as_u64() else {
                        return fail(self, "limit must be a nonnegative integer");
                    };
                    limit = usize::try_from(n).unwrap_or(usize::MAX);
                }
                if args.len() > 2 {
                    return fail(self, "accepts at most two arguments");
                }
                let Some(text) = data.as_str() else {
                    return fail(self, "requires a string");
                };
                let parts = if separator.is_empty() {
                    text.chars()
                        .take(limit)
                        .map(|ch| Value::from(ch.to_string()))
                        .collect()
                } else {
                    text.split(separator).take(limit).map(Value::from).collect()
                };
                Some(Value::Array(parts))
            }
            Trim | TrimStart | TrimEnd => {
                let Some(text) = data.as_str() else {
                    return fail(self, "requires a string");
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
                    return fail(self, "requires exactly one argument");
                };
                let Some(value) = self.expr(expr, scope) else {
                    fail(self, "recorded no message because the argument is missing");
                    return Some(data.clone());
                };
                if method == WithWarning {
                    let message = match value {
                        Value::String(s) => s,
                        value => value.to_string(),
                    };
                    self.problem(ProblemKind::Warning, message, scope.input_path);
                } else {
                    match value {
                        Value::String(message) => {
                            self.problem(ProblemKind::Error, message, scope.input_path)
                        }
                        Value::Object(mut fields) => {
                            if let Some(Value::String(message)) = fields.shift_remove("message") {
                                let extensions = fields.shift_remove("extensions");
                                if extensions.as_ref().is_none_or(Value::is_object) {
                                    for _ in fields.keys() {
                                        fail(self, "ignored an unknown error field");
                                    }
                                    self.problem_with_extensions(
                                        ProblemKind::Error,
                                        message,
                                        scope.input_path,
                                        extensions,
                                    );
                                } else {
                                    fail(self, "requires error extensions to be an object");
                                }
                            } else {
                                fail(self, "requires an error message string");
                            }
                        }
                        _ => {
                            fail(self, "requires a message string or error object");
                        }
                    }
                }
                Some(data.clone())
            }
        }
    }

    fn camel_case_keys(&mut self, input: &Value, deep: bool, path: &InputPath<'_>) -> Value {
        match input {
            Value::Object(fields) => {
                let mut result = Map::new();
                for (key, value) in fields {
                    let normalized = key.to_lower_camel_case();
                    let value = if deep {
                        self.camel_case_keys(value, true, path)
                    } else {
                        value.clone()
                    };
                    if result.insert(normalized, value).is_some() {
                        self.problem(
                            ProblemKind::Mapping,
                            "key collision after camel case conversion",
                            path,
                        );
                    }
                }
                Value::Object(result)
            }
            Value::Array(items) if deep => Value::Array(
                items
                    .iter()
                    .map(|item| self.camel_case_keys(item, true, path))
                    .collect(),
            ),
            _ => input.clone(),
        }
    }
}

fn equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => left.as_f64() == right.as_f64(),
        _ => left == right,
    }
}

pub(crate) fn scalar_string(input: &Value) -> Result<String, &'static str> {
    match input {
        Value::Null => Ok(String::new()),
        Value::String(text) => Ok(text.clone()),
        Value::Number(_) | Value::Bool(_) => Ok(input.to_string()),
        _ => Err("template expressions must return a scalar"),
    }
}
