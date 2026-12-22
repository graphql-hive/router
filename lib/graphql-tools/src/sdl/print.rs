//! SDL text of a [`Document`]: two spaces of indentation, a blank line between definitions

use super::*;
use std::fmt::{self, Display, Formatter, Write};

impl Display for Document<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        for (i, def) in self.defs.iter().enumerate() {
            if i > 0 {
                f.write_str("\n")?;
            }
            def.fmt(f)?;
        }
        Ok(())
    }
}

/// One definition, ending in a newline
impl Display for Def<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Def::Schema(s) => schema(f, s),
            Def::Type(t) => type_def(f, t),
            Def::Directive(d) => directive_def(f, d),
        }
    }
}

/// A value as it'd be written in a document, strings as their raw tokens
impl Display for Value<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        value(f, self)
    }
}

fn description(f: &mut Formatter<'_>, description: Option<&str>, indent: &str) -> fmt::Result {
    match description {
        Some(d) => writeln!(f, "{indent}{d}"),
        None => Ok(()),
    }
}

fn extend(f: &mut Formatter<'_>, extend: bool) -> fmt::Result {
    if extend {
        f.write_str("extend ")?;
    }
    Ok(())
}

fn schema(f: &mut Formatter<'_>, s: &SchemaDef<'_>) -> fmt::Result {
    description(f, s.description, "")?;
    extend(f, s.extend)?;
    f.write_str("schema")?;
    dirs(f, &s.dirs)?;
    if !s.ops.is_empty() {
        f.write_str(" {\n")?;
        for (op, ty) in &s.ops {
            writeln!(f, "  {op}: {ty}")?;
        }
        f.write_str("}")?;
    }
    f.write_str("\n")
}

fn type_def(f: &mut Formatter<'_>, t: &TypeDef<'_>) -> fmt::Result {
    description(f, t.description, "")?;
    extend(f, t.extend)?;
    let word = match t.kind {
        Kind::Scalar => "scalar",
        Kind::Object => "type",
        Kind::Interface => "interface",
        Kind::Union => "union",
        Kind::Enum => "enum",
        Kind::InputObject => "input",
    };
    write!(f, "{word} {}", t.name)?;
    for (i, iface) in t.interfaces.iter().enumerate() {
        f.write_str(if i == 0 { " implements " } else { " & " })?;
        f.write_str(iface)?;
    }
    dirs(f, &t.dirs)?;
    match t.kind {
        Kind::Object | Kind::Interface if !t.fields.is_empty() => {
            f.write_str(" {\n")?;
            for field in &t.fields {
                description(f, field.description, "  ")?;
                write!(f, "  {}", field.name)?;
                args(f, &field.args)?;
                write!(f, ": {}", field.ty)?;
                dirs(f, &field.dirs)?;
                f.write_str("\n")?;
            }
            f.write_str("}")?;
        }
        Kind::Union if !t.members.is_empty() => {
            f.write_str(" = ")?;
            f.write_str(&t.members.join(" | "))?;
        }
        Kind::Enum if !t.values.is_empty() => {
            f.write_str(" {\n")?;
            for v in &t.values {
                description(f, v.description, "  ")?;
                write!(f, "  {}", v.name)?;
                dirs(f, &v.dirs)?;
                f.write_str("\n")?;
            }
            f.write_str("}")?;
        }
        Kind::InputObject if !t.inputs.is_empty() => {
            f.write_str(" {\n")?;
            for v in &t.inputs {
                description(f, v.description, "  ")?;
                f.write_str("  ")?;
                input_value(f, v)?;
                f.write_str("\n")?;
            }
            f.write_str("}")?;
        }
        _ => {}
    }
    f.write_str("\n")
}

fn directive_def(f: &mut Formatter<'_>, d: &DirectiveDef<'_>) -> fmt::Result {
    description(f, d.description, "")?;
    write!(f, "directive @{}", d.name)?;
    args(f, &d.args)?;
    if d.repeatable {
        f.write_str(" repeatable")?;
    }
    writeln!(f, " on {}", d.locations.join(" | "))
}

fn args(f: &mut Formatter<'_>, args: &[InputValue<'_>]) -> fmt::Result {
    if args.is_empty() {
        return Ok(());
    }
    f.write_char('(')?;
    for (i, a) in args.iter().enumerate() {
        if i > 0 {
            f.write_str(if a.description.is_some() { "," } else { ", " })?;
        }
        // a described argument goes on its own line
        if let Some(d) = a.description {
            write!(f, "\n    {d}\n    ")?;
        }
        input_value(f, a)?;
    }
    f.write_char(')')
}

fn input_value(f: &mut Formatter<'_>, v: &InputValue<'_>) -> fmt::Result {
    write!(f, "{}: {}", v.name, v.ty)?;
    if let Some(d) = &v.default {
        f.write_str(" = ")?;
        value(f, d)?;
    }
    dirs(f, &v.dirs)
}

fn dirs(f: &mut Formatter<'_>, dirs: &[Directive<'_>]) -> fmt::Result {
    for d in dirs {
        write!(f, " @{}", d.name)?;
        if d.args.is_empty() {
            continue;
        }
        f.write_char('(')?;
        for (i, (name, v)) in d.args.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{name}: ")?;
            value(f, v)?;
        }
        f.write_char(')')?;
    }
    Ok(())
}

pub(super) fn value(f: &mut Formatter<'_>, v: &Value<'_>) -> fmt::Result {
    match v {
        Value::Var(n) => write!(f, "${n}"),
        Value::Int(n) => write!(f, "{n}"),
        Value::Float(n) => write!(f, "{n:?}"),
        Value::Str(raw) | Value::Enum(raw) => f.write_str(raw),
        Value::Bool(b) => write!(f, "{b}"),
        Value::Null => f.write_str("null"),
        Value::List(items) => {
            f.write_char('[')?;
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                value(f, item)?;
            }
            f.write_char(']')
        }
        Value::Object(fields) => {
            f.write_char('{')?;
            for (i, (name, item)) in fields.iter().enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                write!(f, "{name}: ")?;
                value(f, item)?;
            }
            f.write_char('}')
        }
    }
}
