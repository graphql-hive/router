use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt::Write;

use base64::{engine::general_purpose as b64, Engine as _};
use heck::ToLowerCamelCase;
use sonic_rs::{JsonNumberTrait, JsonValueTrait, Number, Value};

use super::eval::{Eval, Scope, CALL_COST, VALUE_COST};
use super::value::{keep, same, At, Items, Json, ObjectBuilder, Val, View};
use super::{Expr, Literal, Method};

impl<'e, 'v> Eval<'e, 'v> {
    pub(super) fn method<'a>(
        &mut self,
        method: Method,
        args: Option<&'v [Expr]>,
        scope: Scope<'a, 'v>,
    ) -> Option<Val<'a, 'v>>
    where
        'e: 'a,
    {
        use Method::*;
        let data = scope.at;
        // ordered comparisons use the first argument at runtime, even though validation rejects extras.
        if matches!(method, Eq | Ne | Contains | In) && !method.accepts(args) {
            return self.fail();
        }
        let has_args = args.is_some();
        let args = args.unwrap_or_default();
        let arg = |eval: &mut Self| match args.first() {
            Some(first) => eval.expr(first, scope),
            None => eval.fail(),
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
            return self.fail();
        }
        // results that hold data are charged here, scalars once they end up in the output
        let output = match method {
            Echo => return arg(self),
            As | Gt | Gte | Lt | Lte | Add | Sub | Mul | Div | Mod => {
                unreachable!("handled by the caller")
            }
            Map => {
                let Some(expr) = args.first() else {
                    return self.fail();
                };
                if let Some(items) = data.as_items() {
                    self.array(items.iter(), |eval, item| eval.value(expr, scope.at(item)))?
                } else {
                    self.container(|eval| Some(Json::Array(vec![eval.value(expr, scope)?])))?
                }
            }
            // lists are filtered by the caller
            Filter => {
                let Some(expr) = args.first() else {
                    return self.fail();
                };
                let Some(selected) = self.expr(expr, scope)?.at().as_bool() else {
                    return self.fail();
                };
                self.array(selected.then_some(data).into_iter(), |eval, item| {
                    eval.copy(item)
                })?
            }
            Find => {
                let Some(expr) = args.first() else {
                    return self.fail();
                };
                let Some(items) = data.as_items() else {
                    return match self.expr(expr, scope)?.at().as_bool() {
                        Some(true) => Some(data.into()),
                        Some(false) => None,
                        None => self.fail(),
                    };
                };
                for item in items.iter() {
                    self.spend(CALL_COST)?;
                    let result = self.expr(expr, scope.at(item));
                    match result.and_then(|value| value.at().as_bool()) {
                        Some(true) => return Some(item.into()),
                        Some(false) => {}
                        // predicate must be a boolean
                        None => return self.fail(),
                    }
                }
                return None;
            }
            Match => {
                let text = data.as_str();
                // apollo ignores singleton arms; use [@, value] for a fallback.
                for pair in args {
                    let Expr::Array(pair) = pair else {
                        continue;
                    };
                    let [pattern, value] = pair.as_slice() else {
                        continue;
                    };
                    if let (Expr::Literal(Literal::String(pattern)), Some(text)) = (pattern, text) {
                        self.spend(1 + text.len() / 16)?;
                        if pattern == text {
                            return self.expr(value, scope);
                        }
                    } else if let Some(pattern) = self.expr(pattern, scope) {
                        if self.same(pattern.at(), data)? {
                            return self.expr(value, scope);
                        }
                    }
                }
                return self.fail();
            }
            First | Last => match data.view() {
                View::Array(items) => {
                    let index = if method == First {
                        0
                    } else {
                        items.len().wrapping_sub(1)
                    };
                    return items.get(index).map(Val::from);
                }
                View::String("") => return None,
                View::String(_) => {
                    let char = data.substring(|text| {
                        let mut chars = text.char_indices();
                        let first = method == First;
                        char_at(
                            text,
                            if first {
                                chars.next()
                            } else {
                                chars.next_back()
                            },
                        )
                    })?;
                    return Some(self.string(char));
                }
                _ => {
                    self.problems += 1;
                    return Some(data.into());
                }
            },
            // lists are sliced by the caller
            Slice => {
                let Some(text) = data.as_str() else {
                    return self.fail();
                };
                self.spend(text.len() / 16)?;
                let (start, end) = self.bounds(args, text.len(), scope);
                let slice = data.substring(|text| {
                    let offset = |text: &str, chars| {
                        text.char_indices()
                            .nth(chars)
                            .map_or(text.len(), |(offset, _)| offset)
                    };
                    let text = &text[offset(text, start)..];
                    &text[..offset(text, end - start)]
                })?;
                return Some(self.string(slice));
            }
            Size => Json::Number(Number::from(match data.view() {
                View::Array(items) => items.len(),
                View::String(text) => {
                    self.spend(text.len() / 16)?;
                    text.chars().count()
                }
                View::Object(fields) => fields.len(),
                _ => return self.fail(),
            })),
            Entries => {
                let Some(fields) = data.as_fields() else {
                    return self.fail();
                };
                self.container(|eval| {
                    let mut entries = Vec::with_capacity(fields.len());
                    for (key, value) in fields.iter_owned() {
                        entries.push(eval.container(|eval| {
                            eval.spend(VALUE_COST + "keyvalue".len() + key.len())?;
                            Some(Json::Object(vec![
                                (Cow::Borrowed("key"), Json::String(key)),
                                (Cow::Borrowed("value"), eval.copy(value)?),
                            ]))
                        })?);
                    }
                    Some(Json::Array(entries))
                })?
            }
            Get => {
                let key = arg(self)?;
                let key = key.at();
                let result: Option<Val> = match data.view() {
                    View::Array(items) => key
                        .as_i64()
                        .and_then(|index| {
                            let distance = usize::try_from(index.unsigned_abs()).ok()?;
                            items.get(if index < 0 {
                                items.len().checked_sub(distance)?
                            } else {
                                distance
                            })
                        })
                        .map(Val::from),
                    View::String(text) => {
                        self.spend(text.len() / 16)?;
                        key.as_i64()
                            .and_then(|index| {
                                let distance = usize::try_from(index.unsigned_abs()).ok()?;
                                data.substring(|text| {
                                    let mut chars = text.char_indices();
                                    char_at(
                                        text,
                                        if index < 0 {
                                            chars.nth_back(distance - 1)
                                        } else {
                                            chars.nth(distance)
                                        },
                                    )
                                })
                            })
                            .filter(|char| !char.is_empty())
                            .map(|char| self.string(char))
                    }
                    View::Object(fields) => key
                        .as_str()
                        .and_then(|key| self.get(fields, key))
                        .map(Val::from),
                    _ => None,
                };
                return result.or_else(|| self.fail());
            }
            JoinNotNull => {
                let separator = arg(self)?;
                let Some(separator) = separator.at().as_str() else {
                    return self.fail();
                };
                let items = data.as_items();
                let count = items.map_or(1, Items::len);
                self.spend(VALUE_COST + count)?;
                let mut output = String::new();
                let mut first = true;
                for index in 0..count {
                    let item = match items {
                        Some(items) => items.get(index)?.view(),
                        None => data.view(),
                    };
                    if matches!(item, View::Null) {
                        continue;
                    }
                    let start = output.len();
                    if !first {
                        output.push_str(separator);
                    }
                    first = false;
                    match item {
                        View::String(text) => output.push_str(text),
                        View::Number(number) => match number.as_u64() {
                            Some(number) => output.push_str(itoa::Buffer::new().format(number)),
                            None => write!(output, "{number}").ok()?,
                        },
                        View::Bool(value) => write!(output, "{value}").ok()?,
                        _ => return self.fail(),
                    }
                    self.spend(output.len() - start)?;
                }
                Json::String(output.into())
            }
            Eq | Ne => {
                let other = arg(self)?;
                Json::Bool(self.equal(data, other.at())? == (method == Eq))
            }
            Not => match data.as_bool() {
                Some(value) => Json::Bool(!value),
                None => return self.fail(),
            },
            And | Or => {
                let Some(mut result) = data.as_bool() else {
                    return self.fail();
                };
                if !has_args {
                    return self.fail();
                }
                for expr in args {
                    if result == (method == Or) {
                        break;
                    }
                    if let Some(value) = self.expr(expr, scope)?.at().as_bool() {
                        result = value;
                    } else {
                        self.problems += 1;
                    }
                }
                Json::Bool(result)
            }
            Contains | In => {
                let mut found = false;
                if let (In, [Expr::Array(items)]) = (method, args) {
                    // the usual `->in(['a', 'b'])`, without building the list for every call
                    for item in items {
                        let item = self.expr(item, scope).unwrap_or(Val::Owned(Json::Null));
                        found = self.equal(item.at(), data)? || found;
                    }
                } else {
                    let value = arg(self)?;
                    let (haystack, needle) = if method == Contains {
                        (data, value.at())
                    } else {
                        (value.at(), data)
                    };
                    let Some(haystack) = haystack.as_items() else {
                        return self.fail();
                    };
                    found = self.contains(haystack, needle)?;
                }
                Json::Bool(found)
            }
            ToString => {
                if !args.is_empty() {
                    return self.fail();
                }
                if let Some(text) = data.substring(|text| text) {
                    return Some(self.string(text));
                }
                match scalar_string(data) {
                    Ok(text) => return Some(self.string(Cow::Owned(text.into_owned()))),
                    Err(_) => return self.fail(),
                }
            }
            ParseInt => {
                if args.len() > 1 {
                    return self.fail();
                }
                let radix = if let Some(arg) = args.first() {
                    let value = self.expr(arg, scope)?;
                    let Some(radix @ 2..=36) = value.at().as_u64() else {
                        return self.fail();
                    };
                    radix as u32
                } else {
                    10
                };
                let number;
                let text = match data.view() {
                    View::String(text) => text,
                    View::Number(value) => {
                        // the cast truncates and saturates before the digits are read in the requested base.
                        number = match value.as_i64() {
                            Some(n) => n,
                            None => value.as_f64()? as i64,
                        }
                        .to_string();
                        &number
                    }
                    _ => return self.fail(),
                };
                self.spend(text.len())?;
                match i64::from_str_radix(text, radix) {
                    Ok(number) => Json::Number(number.into()),
                    Err(_) => return self.fail(),
                }
            }
            JsonParse | JsonStringify | Encode | Decode => {
                let name;
                let codec = match (method, args) {
                    (JsonParse | JsonStringify, []) if !has_args => "json",
                    (Encode | Decode, [expr]) => {
                        name = self.expr(expr, scope)?;
                        let Some(codec) = name.at().as_str() else {
                            return self.fail();
                        };
                        codec
                    }
                    _ => return self.fail(),
                };
                if matches!(method, Encode | JsonStringify) && codec == "json" {
                    let text = sonic_rs::to_string(&data).ok()?;
                    return Some(self.string(Cow::Owned(text)));
                }
                let Some(text) = data.as_str() else {
                    return self.fail();
                };
                self.spend(text.len())?;
                let text = match (method, codec) {
                    (JsonParse | Decode, "json") => {
                        // the document is kept, and can take far more memory than its text. each
                        // of its keys and values but the first follows one of these
                        let is_delimiter = |b: &u8| matches!(b, b'[' | b'{' | b',' | b':') as u8;
                        // counting in bytes, 255 at a time, compiles to simd
                        let delimiters: usize = text
                            .as_bytes()
                            .chunks(255)
                            .map(|chunk| chunk.iter().map(is_delimiter).sum::<u8>() as usize)
                            .sum();
                        self.spend(DOCUMENT_COST + delimiters * size_of::<Value>())?;
                        return match sonic_rs::from_str(text) {
                            Ok(value) => Some(Val::Doc(keep(self.variables.documents, value))),
                            Err(_) => self.fail(),
                        };
                    }
                    (Encode, "base64") => b64::STANDARD.encode(text),
                    (Encode, "base64url") => b64::URL_SAFE_NO_PAD.encode(text),
                    (Decode, "base64" | "base64url") => match decode_base64(text) {
                        Some(text) => text,
                        None => return self.fail(),
                    },
                    _ => return self.fail(),
                };
                return Some(self.string(Cow::Owned(text)));
            }
            KeysToCamelCase | KeysToCamelCaseDeep => {
                if !matches!(data.view(), View::Object(_)) {
                    return self.fail();
                }
                self.camel_case_keys(data, method == KeysToCamelCaseDeep)?
            }
            Split => {
                let separator = arg(self)?;
                let Some(separator) = separator.at().as_str() else {
                    return self.fail();
                };
                let mut limit = usize::MAX;
                if let Some(value) = args.get(1).and_then(|expr| self.expr(expr, scope)) {
                    let Some(n) = value.at().as_u64() else {
                        return self.fail();
                    };
                    limit = usize::try_from(n).unwrap_or(usize::MAX);
                }
                if args.len() > 2 {
                    return self.fail();
                }
                let Some(text) = data.as_str() else {
                    return self.fail();
                };
                match data.substring(|text| text) {
                    // the text lives long enough to be borrowed by its parts
                    Some(Cow::Borrowed(text)) => {
                        self.split(text, separator, limit, Cow::Borrowed)?
                    }
                    _ => self.split(text, separator, limit, |part| Cow::Owned(part.to_owned()))?,
                }
            }
            Trim | TrimStart | TrimEnd => {
                let Some(text) = data.as_str() else {
                    return self.fail();
                };
                self.spend(text.len())?;
                let trimmed = data.substring(match method {
                    Trim => str::trim,
                    TrimStart => str::trim_start,
                    TrimEnd => str::trim_end,
                    _ => unreachable!(),
                })?;
                return Some(self.string(trimmed));
            }
            WithError | WithWarning => {
                let [expr] = args else {
                    return self.fail();
                };
                // the message isn't reported to clients, it only counts as a problem
                self.expr(expr, scope);
                self.problems += 1;
                return Some(data.into());
            }
        };
        Some(Val::Owned(output))
    }

    fn split<'t>(
        &mut self,
        text: &'t str,
        separator: &str,
        limit: usize,
        keep: impl Fn(&'t str) -> Cow<'v, str>,
    ) -> Option<Json<'v>> {
        self.spend(VALUE_COST)?;
        let mut parts = Vec::new();
        let mut push = |part: &'t str| {
            self.spend(VALUE_COST + part.len())?;
            parts.push(Json::String(keep(part)));
            Some(())
        };
        if separator.is_empty() {
            for (start, char) in text.char_indices().take(limit) {
                push(char_at(text, Some((start, char))))?;
            }
        } else {
            for part in text.split(separator).take(limit) {
                push(part)?;
            }
        }
        Some(Json::Array(parts))
    }

    // `order` and `math` are apart from `method` because they usually run for every item of a
    // list, which a call to such a large function would slow down
    pub(super) fn order<'a>(
        &mut self,
        method: Method,
        args: Option<&'v [Expr]>,
        scope: Scope<'a, 'v>,
    ) -> Option<Val<'a, 'v>>
    where
        'e: 'a,
    {
        let Some(other) = args.and_then(<[_]>::first) else {
            return self.fail();
        };
        let other = self.expr(other, scope)?;
        let (data, other) = (scope.at, other.at());
        let ordering = if let (Some(left), Some(right)) = (data.as_number(), other.as_number()) {
            left.as_f64()?.partial_cmp(&right.as_f64()?)?
        } else if let (Some(left), Some(right)) = (data.as_str(), other.as_str()) {
            self.spend(left.len().min(right.len()) / 16)?;
            left.cmp(right)
        } else {
            return self.fail();
        };
        Some(Val::Owned(Json::Bool(match method {
            Method::Gt => ordering == Ordering::Greater,
            Method::Gte => ordering != Ordering::Less,
            Method::Lt => ordering == Ordering::Less,
            Method::Lte => ordering != Ordering::Greater,
            _ => unreachable!(),
        })))
    }

    pub(super) fn math<'a>(
        &mut self,
        method: Method,
        args: Option<&'v [Expr]>,
        scope: Scope<'a, 'v>,
    ) -> Option<Val<'a, 'v>>
    where
        'e: 'a,
    {
        use Method::*;
        let (Some(mut result), Some(args)) = (scope.at.as_number(), args) else {
            return self.fail();
        };
        for expr in args {
            let value = self.expr(expr, scope);
            let Some(value) = value.and_then(|value| value.at().as_number()) else {
                return self.fail();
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
                return self.fail();
            };
            result = next;
        }
        Some(Val::Owned(Json::Number(result)))
    }

    /// A string that a method returns. Copied text is charged right away, borrowed text once it
    /// ends up in the output.
    fn string<'a>(&mut self, text: Cow<'v, str>) -> Val<'a, 'v> {
        if let Cow::Owned(text) = &text {
            // running out ends the evaluation at the next step
            let _ = self.spend(VALUE_COST + text.len());
        }
        Val::Owned(Json::String(text))
    }

    pub(super) fn bounds<'a>(
        &mut self,
        args: &'v [Expr],
        length: usize,
        scope: Scope<'a, 'v>,
    ) -> (usize, usize)
    where
        'e: 'a,
    {
        let mut bound = |n, default| {
            args.get(n)
                .and_then(|arg| self.expr(arg, scope))
                .and_then(|value| value.at().as_i64())
                .unwrap_or(default)
                .clamp(0, length as i64) as usize
        };
        let start = bound(0, 0);
        (start, bound(1, length as i64).max(start))
    }

    fn contains(&mut self, haystack: Items<'_, 'v>, needle: At<'_, 'v>) -> Option<bool> {
        // charging once for the scan keeps the common cases tight loops
        let (position, item_cost) = match needle.view() {
            View::Number(needle) => {
                let needle = needle.as_f64()?;
                let position = match haystack {
                    Items::Doc(items) => self.position_of_number(items, needle),
                    Items::Built(items) => items.iter().position(|item| {
                        let number = item.at().as_number();
                        number.is_some_and(|number| number.as_f64() == Some(needle))
                    }),
                };
                (position, 1)
            }
            View::String(needle) => {
                let position = haystack
                    .iter()
                    .position(|item| item.as_str() == Some(needle));
                (position, 1 + needle.len() / 16)
            }
            _ => {
                for item in haystack.iter() {
                    if self.same(item, needle)? {
                        return Some(true);
                    }
                }
                return Some(false);
            }
        };
        self.spend(position.unwrap_or(haystack.len()).saturating_mul(item_cost))?;
        Some(position.is_some())
    }

    fn position_of_number(&mut self, items: &'v [Value], needle: f64) -> Option<usize> {
        let (scanned, numbers) = &mut self.scanned;
        if !std::ptr::eq(*scanned, items) {
            self.scanned = (items, None);
            return items.iter().position(|item| item.as_f64() == Some(needle));
        }
        // nothing equals NaN
        let numbers = numbers.get_or_insert_with(|| {
            let numbers = items.iter().map(|item| item.as_f64().unwrap_or(f64::NAN));
            numbers.collect()
        });
        numbers.iter().position(|number| *number == needle)
    }

    /// Compares numbers by value, so that `1` equals `1.0`.
    fn equal(&mut self, left: At<'_, 'v>, right: At<'_, 'v>) -> Option<bool> {
        match (left.view(), right.view()) {
            (View::Number(left), View::Number(right)) => {
                self.spend(1)?;
                Some(left.as_f64() == right.as_f64())
            }
            _ => self.same(left, right),
        }
    }

    /// `left == right`, charging for the parts that are compared.
    fn same(&mut self, left: At<'_, 'v>, right: At<'_, 'v>) -> Option<bool> {
        same(left, right, &mut |bytes| self.spend(bytes))
    }

    fn camel_case_keys(&mut self, input: At<'_, 'v>, deep: bool) -> Option<Json<'v>> {
        match input.view() {
            View::Object(fields) => self.container(|eval| {
                let mut result = ObjectBuilder::with_capacity(fields.len());
                for (key, value) in fields.iter() {
                    let normalized = key.to_lower_camel_case();
                    eval.spend(normalized.len())?;
                    let value = if deep {
                        eval.camel_case_keys(value, true)?
                    } else {
                        eval.copy(value)?
                    };
                    if result.insert(normalized.into(), value) {
                        // key collision after camel case conversion
                        eval.problems += 1;
                    }
                }
                Some(result.finish())
            }),
            View::Array(items) if deep => {
                self.array(items.iter(), |eval, item| eval.camel_case_keys(item, true))
            }
            _ => self.copy(input),
        }
    }
}

/// Budget for the memory that a parsed document takes in addition to its text.
const DOCUMENT_COST: usize = 512;

/// The text of one of the `char_indices` of `text`, or nothing.
fn char_at(text: &str, char: Option<(usize, char)>) -> &str {
    char.map_or("", |(start, char)| &text[start..start + char.len_utf8()])
}

fn decode_base64(text: &str) -> Option<String> {
    let mut input = Cow::Borrowed(text);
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

/// Converts a JSON scalar to template text, treating null as an empty string.
pub(crate) fn scalar_string<'a>(input: At<'a, '_>) -> Result<Cow<'a, str>, &'static str> {
    Ok(match input.view() {
        View::Null => Cow::Borrowed(""),
        View::String(text) => Cow::Borrowed(text),
        View::Number(number) => Cow::Owned(number.to_string()),
        View::Bool(true) => Cow::Borrowed("true"),
        View::Bool(false) => Cow::Borrowed("false"),
        _ => return Err("template expressions must return a scalar"),
    })
}
