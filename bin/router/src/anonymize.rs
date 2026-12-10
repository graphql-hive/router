//! Anonymizes a supergraph and its operations with a secret key.
//!
//! Every name and string goes through BLAKE3 in keyed mode, so the same key always gives the
//! same output. That's what lets operations be anonymized on their own, without the
//! supergraph and without a mapping file. Without the key there's no way to run a dictionary
//! attack against the output, with the key there is, so treat it like a password.
//!
//! Names are mapped by kind (type, field, argument...), never by coordinate.
//! `User.id` and `Node.id` both become the same `f_...`, which keeps interfaces valid
//! and means operations need no schema to be anonymized.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write;
use std::path::Path;

use bumpalo::Bump;
use hive_graphql_doc::doc::{self, Doc};
use hive_graphql_doc::sdl::{self, Def, Dir, Document, Field, InputValue, Ty, TypeDef, Value};
use hive_graphql_doc::unquote;
use rand::TryRng;

const KEY_ENV: &str = "HIVE_ANON_KEY";

const SPEC_URL: &str = "https://specs.apollo.dev/";

const SUPPORTED_SPECS: &[&str] = &[
    "link",
    "join",
    "context",
    "tag",
    "cost",
    "inaccessible",
    "policy",
    "requiresScopes",
    "authenticated",
];

const KEPT_TYPES: &[&str] = &[
    "String",
    "Int",
    "Float",
    "Boolean",
    "ID",
    "Query",
    "Mutation",
    "Subscription",
];

// types and directives namespaced by a spec, `join__Graph`, `link__Import` and friends
const SPEC_PREFIXES: &[&str] = &[
    "join__",
    "link__",
    "core__",
    "context__",
    "federation__",
    "inaccessible__",
    "tag__",
    "authenticated__",
    "requiresScopes__",
    "policy__",
    "cost__",
    "listSize__",
];

const KEPT_DIRECTIVES: &[&str] = &[
    "skip",
    "include",
    "deprecated",
    "specifiedBy",
    "oneOf",
    "defer",
    "stream",
    "link",
    "core",
    "inaccessible",
    "tag",
    "authenticated",
    "requiresScopes",
    "policy",
    "context",
    "cost",
    "listSize",
];

const USAGE: &str = "\
Usage:
  hive_router anonymize keygen
  hive_router anonymize supergraph [--key-file <path>] <supergraph.graphql>
  hive_router anonymize operation [--key-file <path>] <operation.graphql>

The key comes from --key-file or the HIVE_ANON_KEY env var, 64 hex characters made by `keygen`.
Use the same key for the supergraph and its operations.";

#[derive(Clone, Copy)]
enum Kind {
    Type,
    Field,
    Argument,
    InputField,
    EnumValue,
    Directive,
    Subgraph,
    Context,
    Variable,
    Operation,
    Fragment,
    String,
    Number,
}

impl Kind {
    // doubles as the domain separator in the hash, so every kind needs its own
    fn prefix(self) -> &'static str {
        match self {
            Kind::Type => "T",
            Kind::Field => "f",
            Kind::Argument => "a",
            Kind::InputField => "i",
            Kind::EnumValue => "E",
            Kind::Directive => "d",
            Kind::Subgraph => "g",
            Kind::Context => "c",
            Kind::Variable => "v",
            Kind::Operation => "O",
            Kind::Fragment => "F",
            Kind::String => "s",
            Kind::Number => "n",
        }
    }
}

fn is_spec(name: &str) -> bool {
    name.starts_with("__") || SPEC_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

fn is_kept_directive(name: &str) -> bool {
    KEPT_DIRECTIVES.contains(&name) || is_spec(name)
}

pub struct Anonymizer {
    key: [u8; 32],
}

impl Anonymizer {
    pub fn new(key: [u8; 32]) -> Self {
        Self { key }
    }

    pub fn from_hex(hex: &str) -> Result<Self, String> {
        let hex = hex.trim();
        if hex.len() != 64 || !hex.is_ascii() {
            return Err("the key has to be 64 hex characters (256 bits)".into());
        }
        let mut key = [0u8; 32];
        for (i, byte) in key.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
                .map_err(|_| "the key has to be 64 hex characters (256 bits)")?;
        }
        Ok(Self::new(key))
    }

    /// 256 bits from the OS random source, hex encoded.
    pub fn generate_key() -> Result<String, String> {
        let mut key = [0u8; 32];
        rand::rngs::SysRng
            .try_fill_bytes(&mut key)
            .map_err(|err| format!("failed to read OS randomness: {err}"))?;
        Ok(to_hex(&key))
    }

    pub fn anonymize_supergraph(&self, sdl: &str) -> Result<String, String> {
        let mut output = Vec::with_capacity(sdl.len());
        self.anonymize_supergraph_to(sdl, &mut output)?;
        String::from_utf8(output).map_err(|err| err.to_string())
    }

    /// Writes each definition out as soon as it's done, so the anonymized supergraph is never
    /// in memory as a whole.
    pub fn anonymize_supergraph_to(
        &self,
        sdl: &str,
        output: &mut impl std::io::Write,
    ) -> Result<(), String> {
        let arena = Bump::new();
        let mut run = Run::new(&self.key, &arena);
        let mut document = sdl::parse(sdl)?;
        run.aliases = run.spec_aliases(&document)?;
        run.supergraph(&mut document, output)
    }

    pub fn anonymize_operation(&self, source: &str) -> Result<String, String> {
        let arena = Bump::new();
        Run::new(&self.key, &arena).operation_document(source)
    }

    #[cfg(test)]
    fn name(&self, kind: Kind, input: &str) -> String {
        let arena = Bump::new();
        Run::new(&self.key, &arena).name(kind, input).to_string()
    }
}

// one document's worth of work. Names live in the arena, so the AST borrows them instead of
// owning a `String` each, and it all goes away in one go when the run is done
struct Run<'a> {
    key: &'a [u8; 32],
    arena: &'a Bump,
    // input -> output for each kind, names repeat a lot so this skips most of the hashing
    cache: RefCell<[HashMap<&'a str, &'a str>; Kind::Number as usize + 1]>,
    // output -> input, to catch a collision instead of silently merging two names
    seen: RefCell<HashMap<&'a str, &'a str>>,
    // `key: "id"` shows up on every entity in every subgraph, parse each field set only once
    field_sets: RefCell<HashMap<&'a str, &'a str>>,
    // spec directives imported under another name, `@myCost` -> `cost`
    aliases: HashMap<&'a str, &'a str>,
    // set when the definition being worked on uses something we can't anonymize
    unsupported: RefCell<Option<String>>,
}

impl<'a> Run<'a> {
    fn new(key: &'a [u8; 32], arena: &'a Bump) -> Self {
        Self {
            key,
            arena,
            cache: RefCell::default(),
            seen: RefCell::default(),
            field_sets: RefCell::default(),
            aliases: HashMap::new(),
            unsupported: RefCell::default(),
        }
    }

    fn digest(&self, kind: Kind, input: &str) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new_keyed(self.key);
        hasher.update(kind.prefix().as_bytes());
        hasher.update(&[0]);
        hasher.update(input.as_bytes());
        *hasher.finalize().as_bytes()
    }

    fn name(&self, kind: Kind, input: &str) -> &'a str {
        if let Some(output) = self.cache.borrow()[kind as usize].get(input) {
            return output;
        }
        // 64 bits, collisions are astronomically unlikely, but checked anyway
        let digest = self.digest(kind, input);
        let mut output = bumpalo::collections::String::with_capacity_in(18, self.arena);
        output.push_str(kind.prefix());
        output.push('_');
        for byte in &digest[..8] {
            let _ = write!(output, "{byte:02x}");
        }
        let output = output.into_bump_str();
        let input = &*self.arena.alloc_str(input);
        if let Some(previous) = self.seen.borrow_mut().insert(output, input) {
            assert!(
                previous == input,
                "hash collision between {previous:?} and {input:?}, generate another key"
            );
        }
        self.cache.borrow_mut()[kind as usize].insert(input, output);
        output
    }

    // kept names come back as they are, so these work on strings that aren't from the arena too
    fn type_name<'n>(&self, name: &'n str) -> &'n str
    where
        'a: 'n,
    {
        if KEPT_TYPES.contains(&name) || is_spec(name) {
            name
        } else {
            self.name(Kind::Type, name)
        }
    }

    fn field_name<'n>(&self, name: &'n str) -> &'n str
    where
        'a: 'n,
    {
        if name.starts_with("__") {
            name
        } else {
            self.name(Kind::Field, name)
        }
    }

    // composition can import a spec directive under another name, e.g.
    // `@link(url: "https://specs.apollo.dev/cost/v0.1", import: [{ name: "@cost", as: "@myCost" }])`.
    // The schema definition carries those, and it has to be read before anything uses them
    fn spec_aliases(&self, document: &Document<'a>) -> Result<HashMap<&'a str, &'a str>, String> {
        let mut aliases = HashMap::new();
        let Some(schema) = document.defs.iter().find_map(|def| match def {
            Def::Schema(schema) => Some(schema),
            _ => None,
        }) else {
            return Ok(aliases);
        };
        for link in schema.dirs.iter().filter(|d| d.name == "link") {
            let url = link.arg("url").and_then(string);
            let spec = url.as_deref().and_then(|url| url.strip_prefix(SPEC_URL));
            if let Some(spec) = spec {
                let name = spec.split('/').next().unwrap_or_default();
                if !SUPPORTED_SPECS.contains(&name) {
                    return Err(format!(
                        "the supergraph links {SPEC_URL}{spec}, which Hive's composition and router don't support"
                    ));
                }
            }
            let Some(Value::List(imports)) = link.arg("import").filter(|_| spec.is_some()) else {
                continue;
            };
            for import in imports {
                let Value::Object(fields) = import else {
                    continue;
                };
                let field = |key| {
                    fields
                        .iter()
                        .find(|(name, _)| *name == key)
                        .and_then(|(_, value)| string(value))
                };
                let (Some(name), Some(alias)) = (field("name"), field("as")) else {
                    continue;
                };
                if let (Some(name), Some(alias)) = (name.strip_prefix('@'), alias.strip_prefix('@'))
                {
                    aliases.insert(&*self.arena.alloc_str(alias), &*self.arena.alloc_str(name));
                }
            }
        }
        Ok(aliases)
    }

    fn directive_name<'n>(&self, name: &'n str) -> &'n str
    where
        'a: 'n,
    {
        if is_kept_directive(name) {
            name
        } else {
            self.name(Kind::Directive, name)
        }
    }

    // `@link` imports are `"@directive"` or a type name
    fn import_name(&self, name: &str) -> String {
        match name.strip_prefix('@') {
            Some(directive) => format!("@{}", self.directive_name(directive)),
            None => self.type_name(name).to_string(),
        }
    }

    fn number(&self, input: impl std::fmt::Display) -> u32 {
        // digits fit on the stack, no need for a `String` per number
        let mut buf = [0u8; 64];
        let mut cursor = std::io::Cursor::new(&mut buf[..]);
        let _ = std::io::Write::write_fmt(&mut cursor, format_args!("{input}"));
        let len = cursor.position() as usize;
        let digits = std::str::from_utf8(&buf[..len]).unwrap_or_default();
        let digest = self.digest(Kind::Number, digits);
        u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]])
    }

    fn value(&self, value: &mut Value<'a>) {
        match value {
            Value::Var(name) => *name = self.name(Kind::Variable, name),
            Value::Int(number) => *number = (self.number(*number) >> 1) as i64,
            // the .5 keeps it a float when printed
            Value::Float(float) => *float = (self.number(*float) % 1_000_000) as f64 + 0.5,
            Value::Str(raw) => {
                let name = self.name(Kind::String, &unquote(raw));
                *raw = self.quoted(name);
            }
            Value::Enum(name) => *name = self.name(Kind::EnumValue, name),
            Value::List(items) => items.iter_mut().for_each(|item| self.value(item)),
            Value::Object(fields) => {
                for (name, value) in fields {
                    *name = self.name(Kind::InputField, name);
                    self.value(value);
                }
            }
            Value::Bool(_) | Value::Null => {}
        }
    }

    // a string token for `text`, quotes and escapes included
    fn quoted(&self, text: &str) -> &'a str {
        let mut out = bumpalo::collections::String::with_capacity_in(text.len() + 2, self.arena);
        out.push('"');
        for c in text.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c => out.push(c),
            }
        }
        out.push('"');
        out.into_bump_str()
    }

    fn arguments(&self, arguments: &mut [(&'a str, Value<'a>)]) {
        for (name, value) in arguments {
            *name = self.name(Kind::Argument, name);
            self.value(value);
        }
    }

    fn type_ref(&self, ty: &mut Ty<'a>) {
        match ty {
            Ty::Named(name) => *name = self.type_name(name),
            Ty::List(inner) | Ty::NonNull(inner) => self.type_ref(inner),
        }
    }

    // `[User!]!` as a string, like in `@join__field(type:)`
    fn type_string(&self, ty: &str) -> String {
        let name = ty.trim_matches(|c: char| matches!(c, '[' | ']' | '!') || c.is_whitespace());
        if name.is_empty() || KEPT_TYPES.contains(&name) || is_spec(name) {
            return ty.to_string();
        }
        let start = name.as_ptr() as usize - ty.as_ptr() as usize;
        let mut out = ty.to_string();
        out.replace_range(start..start + name.len(), self.name(Kind::Type, name));
        out
    }

    // `id organization { id }` as a string, like in `@join__type(key:)`
    fn field_set(&self, fields: &str) -> &'a str {
        let trimmed = fields.trim();
        if let Some(output) = self.field_sets.borrow().get(trimmed) {
            return output;
        }
        // context selections come wrapped in braces already, keys and requires don't
        let braced = trimmed.starts_with('{');
        // parsed from an arena copy, so its names can be swapped for arena ones
        let source: &'a str = if braced {
            self.arena.alloc_str(trimmed)
        } else {
            bumpalo::format!(in self.arena, "{{{}}}", trimmed).into_bump_str()
        };
        let mut document =
            doc::parse(source).unwrap_or_else(|err| panic!("invalid field set {fields:?}: {err}"));
        self.operation_names(&mut document);
        let printed = print_operations(&document);
        // strings are hashed by now, so there's no whitespace inside a value to break
        let mut output = bumpalo::collections::String::with_capacity_in(printed.len(), self.arena);
        for word in printed.split_whitespace() {
            if !output.is_empty() {
                output.push(' ');
            }
            output.push_str(word);
        }
        let output = output.into_bump_str();
        let output = if braced {
            output
        } else {
            output
                .strip_prefix("{ ")
                .and_then(|inner| inner.strip_suffix(" }"))
                .unwrap_or(output)
        };
        let key = if braced {
            source
        } else {
            &source[1..source.len() - 1]
        };
        self.field_sets.borrow_mut().insert(key, output);
        output
    }

    fn directives(&self, directives: &mut [Dir<'a>]) {
        for directive in directives {
            // join v0.5 defines it, but only Apollo Connectors and the like use it, and those
            // aren't supported by our composition or router
            if directive.name == "join__directive" {
                self.unsupported.replace(Some(
                    "the supergraph uses @join__directive, which Hive's composition and router don't support".into(),
                ));
            }
            if let Some(spec) = self.aliases.get(directive.name).copied() {
                // the spec's rules for the arguments, but the name is the subgraphs' own
                self.spec_directive(spec, directive);
                directive.name = self.name(Kind::Directive, directive.name);
            } else if is_kept_directive(directive.name) {
                self.spec_directive(directive.name, directive);
            } else {
                directive.name = self.name(Kind::Directive, directive.name);
                self.arguments(&mut directive.args);
            }
        }
    }

    // a string argument set to `text`
    fn set(&self, raw: &mut &'a str, text: &str) {
        *raw = self.quoted(text);
    }

    // spec directives keep their name and argument names, the values are what carries user data
    // `name` is the spec's name for the directive, which differs from its own for aliases
    fn spec_directive(&self, name: &'a str, directive: &mut Dir<'a>) {
        let spec_link = name == "link"
            && directive
                .arg("url")
                .and_then(string)
                .is_some_and(|url| url.starts_with(SPEC_URL));
        for (arg, value) in &mut directive.args {
            match (name, *arg, value) {
                // the spec itself is public, the names a subgraph imported it under aren't
                ("link", "import", Value::List(items)) if spec_link => {
                    for item in items {
                        let Value::Object(fields) = item else {
                            continue;
                        };
                        for (key, value) in fields {
                            if let ("as", Value::Str(s)) = (*key, value) {
                                self.set(s, &self.import_name(&unquote(s)));
                            }
                        }
                    }
                }
                ("link", _, _) if spec_link => {}
                // a custom spec, like the ones `@composeDirective` brings in. It has to stay a
                // `.../name/vX.Y` URL, and its imports have to match the renamed directives
                ("link", "url", Value::Str(s)) => {
                    let url = unquote(s);
                    let version = url.rsplit('/').next().filter(|v| v.starts_with('v'));
                    let renamed = format!(
                        "https://{}.invalid/{}/{}",
                        self.name(Kind::String, &url).replace('_', "-"),
                        self.name(Kind::Directive, &url),
                        version.unwrap_or("v1.0")
                    );
                    self.set(s, &renamed);
                }
                ("link", "import", Value::List(items)) => {
                    for item in items {
                        match item {
                            Value::Str(s) => self.set(s, &self.import_name(&unquote(s))),
                            // `{ name: "@a", as: "@b" }`, the keys are part of the link spec
                            Value::Object(fields) => {
                                for (_, value) in fields {
                                    if let Value::Str(s) = value {
                                        self.set(s, &self.import_name(&unquote(s)));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                ("link", "for", _) => {}
                ("core", _, _) => {}
                ("cost", "weight", _) => {}
                ("listSize", "assumedSize" | "requireOneSlicingArgument", _) => {}
                ("join__type" | "join__field", "key" | "requires" | "provides", Value::Str(s)) => {
                    let fields = self.field_set(&unquote(s));
                    self.set(s, fields);
                }
                ("join__field", "type", Value::Str(s))
                | ("join__implements", "interface", Value::Str(s))
                | ("join__unionMember", "member", Value::Str(s)) => {
                    let ty = self.type_string(&unquote(s));
                    self.set(s, &ty);
                }
                ("join__graph", "name", Value::Str(s))
                | ("join__field", "override", Value::Str(s)) => {
                    let name = self.name(Kind::Subgraph, &unquote(s));
                    self.set(s, name);
                }
                // `.invalid` never resolves, so nothing can reach the real subgraph by accident
                ("join__graph", "url", Value::Str(s)) => {
                    let url = format!(
                        "https://{}.invalid/graphql",
                        self.name(Kind::String, &unquote(s)).replace('_', "-")
                    );
                    self.set(s, &url);
                }
                // percentages drive progressive override, the planner has to see them
                ("join__field", "overrideLabel", Value::Str(s))
                    if unquote(s).starts_with("percent(") => {}
                ("join__field", "contextArguments", Value::List(items)) => {
                    for item in items {
                        let Value::Object(fields) = item else {
                            self.value(item);
                            continue;
                        };
                        for (key, value) in fields {
                            match (*key, value) {
                                ("context", Value::Str(s)) => {
                                    let name = self.name(Kind::Context, &unquote(s));
                                    self.set(s, name);
                                }
                                ("name", Value::Str(s)) => {
                                    let name = self.name(Kind::Argument, &unquote(s));
                                    self.set(s, name);
                                }
                                ("type", Value::Str(s)) => {
                                    let ty = self.type_string(&unquote(s));
                                    self.set(s, &ty);
                                }
                                ("selection", Value::Str(s)) => {
                                    let fields = self.field_set(&unquote(s));
                                    self.set(s, fields);
                                }
                                (_, value) => self.value(value),
                            }
                        }
                    }
                }
                ("context", "name", Value::Str(s)) => {
                    let name = self.name(Kind::Context, &unquote(s));
                    self.set(s, name);
                }
                // `input.first` is an argument followed by input fields
                ("listSize", "slicingArguments", Value::List(items)) => {
                    for item in items {
                        let Value::Str(path) = item else {
                            continue;
                        };
                        let renamed = unquote(path)
                            .split('.')
                            .enumerate()
                            .map(|(i, step)| {
                                let kind = if i == 0 {
                                    Kind::Argument
                                } else {
                                    Kind::InputField
                                };
                                self.name(kind, step)
                            })
                            .collect::<Vec<_>>()
                            .join(".");
                        self.set(path, &renamed);
                    }
                }
                ("listSize", "sizedFields", Value::List(items)) => {
                    for item in items {
                        if let Value::Str(s) = item {
                            let fields = self.field_set(&unquote(s));
                            self.set(s, fields);
                        }
                    }
                }
                (_, _, value) => self.value(value),
            }
        }
    }

    fn fields(&self, fields: &mut [Field<'a>]) {
        for field in fields {
            field.desc = None;
            field.name = self.field_name(field.name);
            self.input_values(&mut field.args, Kind::Argument);
            self.type_ref(&mut field.ty);
            self.directives(&mut field.dirs);
        }
    }

    fn input_values(&self, values: &mut [InputValue<'a>], kind: Kind) {
        for value in values {
            value.desc = None;
            value.name = self.name(kind, value.name);
            self.type_ref(&mut value.ty);
            if let Some(default) = &mut value.default {
                self.value(default);
            }
            self.directives(&mut value.dirs);
        }
    }

    fn rename_all(&self, names: &mut [&'a str]) {
        for name in names {
            *name = self.type_name(name);
        }
    }

    // one definition at a time, straight into the output, so the anonymized supergraph is never
    // in memory as a whole
    fn supergraph(
        &self,
        document: &mut Document<'a>,
        output: &mut impl std::io::Write,
    ) -> Result<(), String> {
        if document.defs.is_empty() {
            return Err("the supergraph has no definitions".into());
        }
        for (i, definition) in document.defs.iter_mut().enumerate() {
            match definition {
                Def::Schema(schema) => {
                    if schema.extend {
                        return Err("a supergraph can't have type extensions".into());
                    }
                    schema.desc = None;
                    self.directives(&mut schema.dirs);
                    for (_, root) in &mut schema.ops {
                        *root = self.type_name(root);
                    }
                }
                Def::Directive(directive) => {
                    directive.desc = None;
                    if self.aliases.contains_key(directive.name) {
                        // same arguments as the spec directive, only the name is hashed
                        directive.name = self.name(Kind::Directive, directive.name);
                    } else if !is_kept_directive(directive.name) {
                        directive.name = self.name(Kind::Directive, directive.name);
                        self.input_values(&mut directive.args, Kind::Argument);
                    }
                }
                Def::Type(definition) => {
                    if definition.extend {
                        return Err("a supergraph can't have type extensions".into());
                    }
                    self.type_definition(definition)
                }
            }
            if let Some(err) = self.unsupported.take() {
                return Err(err);
            }
            // a blank line between definitions
            let separator = if i > 0 { "\n" } else { "" };
            write!(output, "{separator}{definition}").map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    fn type_definition(&self, definition: &mut TypeDef<'a>) {
        // spec types stay as they are, except the subgraph names in `join__Graph`
        if is_spec(definition.name) && definition.name != "join__Graph" {
            return;
        }
        definition.desc = None;
        definition.name = self.type_name(definition.name);
        self.rename_all(&mut definition.interfaces);
        self.rename_all(&mut definition.members);
        self.directives(&mut definition.dirs);
        self.fields(&mut definition.fields);
        self.input_values(&mut definition.inputs, Kind::InputField);
        for value in &mut definition.values {
            value.desc = None;
            value.name = self.name(Kind::EnumValue, value.name);
            self.directives(&mut value.dirs);
        }
    }

    // An operation document is a set of flat tables, so every name gets renamed by going
    // through them, no tree to walk
    fn operation_names(&self, document: &mut Doc<'a>) {
        for op in &mut document.ops {
            if let Some(name) = &mut op.name {
                *name = self.name(Kind::Operation, name);
            }
        }
        for fragment in &mut document.frags {
            fragment.name = self.name(Kind::Fragment, fragment.name);
            fragment.cond = self.type_name(fragment.cond);
        }
        // aliases and field names share the response keys, so they have to map the same way,
        // `id: price` has to clash with `id` exactly like before
        for field in &mut document.fields {
            if let Some(alias) = &mut field.alias {
                *alias = self.field_name(alias);
            }
            field.name = self.field_name(field.name);
        }
        for spread in &mut document.spreads {
            spread.name = self.name(Kind::Fragment, spread.name);
        }
        for inline in &mut document.inlines {
            if let Some(cond) = &mut inline.cond {
                *cond = self.type_name(cond);
            }
        }
        for var in &mut document.vars {
            var.name = self.name(Kind::Variable, var.name);
            self.type_ref(&mut var.ty);
            if let Some(default) = &mut var.default {
                self.value(default);
            }
        }
        // `@skip(if:)` and friends keep their argument names, the rest are hashed like field
        // arguments
        let mut kept_args = vec![false; document.args.len()];
        for dir in &mut document.dirs {
            if is_kept_directive(dir.name) {
                kept_args[dir.args.0 as usize..dir.args.1 as usize].fill(true);
            } else {
                dir.name = self.name(Kind::Directive, dir.name);
            }
        }
        for (arg, kept) in document.args.iter_mut().zip(kept_args) {
            if !kept {
                arg.name = self.name(Kind::Argument, arg.name);
            }
            self.value(&mut arg.value);
        }
    }

    fn operation_document(&self, source: &'a str) -> Result<String, String> {
        let mut document = doc::parse(source).map_err(|err| err.to_string())?;
        self.operation_names(&mut document);
        Ok(print_operations(&document))
    }
}

// the first string an argument value has, quotes off
fn string<'v>(value: &'v Value<'_>) -> Option<std::borrow::Cow<'v, str>> {
    match value {
        Value::Str(raw) => Some(unquote(raw)),
        _ => None,
    }
}

/// Operations and fragments, two spaces of indentation, a blank line between definitions
fn print_operations(document: &Doc<'_>) -> String {
    let mut out = String::new();
    for (i, def) in document.defs.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        match *def {
            doc::Def::Op(i) => {
                let op = &document.ops[i as usize];
                let keyword = match op.kind {
                    doc::OpKind::Shorthand => "",
                    doc::OpKind::Query => "query",
                    doc::OpKind::Mutation => "mutation",
                    doc::OpKind::Subscription => "subscription",
                };
                out.push_str(keyword);
                if let Some(name) = op.name {
                    let _ = write!(out, " {name}");
                }
                let vars = document.vars(op.vars);
                for (i, var) in vars.iter().enumerate() {
                    out.push_str(if i == 0 { "(" } else { ", " });
                    let _ = write!(out, "${}: {}", var.name, var.ty);
                    if let Some(default) = &var.default {
                        let _ = write!(out, " = {default}");
                    }
                }
                if !vars.is_empty() {
                    out.push(')');
                }
                print_directives(&mut out, document, op.dirs);
                if !keyword.is_empty() {
                    out.push(' ');
                }
                print_set(&mut out, document, op.set, 0);
            }
            doc::Def::Frag(i) => {
                let fragment = &document.frags[i as usize];
                let _ = write!(out, "fragment {} on {}", fragment.name, fragment.cond);
                print_directives(&mut out, document, fragment.dirs);
                out.push(' ');
                print_set(&mut out, document, fragment.set, 0);
            }
        }
        out.push('\n');
    }
    out
}

fn print_set(out: &mut String, document: &Doc<'_>, set: doc::Range, depth: usize) {
    out.push_str("{\n");
    let indent = "  ".repeat(depth + 1);
    for sel in document.set(set) {
        out.push_str(&indent);
        match *sel {
            doc::Sel::Field(i) => {
                let field = &document.fields[i as usize];
                if let Some(alias) = field.alias {
                    let _ = write!(out, "{alias}: ");
                }
                out.push_str(field.name);
                let args = document.args(field.args);
                for (i, arg) in args.iter().enumerate() {
                    out.push_str(if i == 0 { "(" } else { ", " });
                    let _ = write!(out, "{}: {}", arg.name, arg.value);
                }
                if !args.is_empty() {
                    out.push(')');
                }
                print_directives(out, document, field.dirs);
                if field.set.0 != field.set.1 {
                    out.push(' ');
                    print_set(out, document, field.set, depth + 1);
                }
            }
            doc::Sel::Spread(i) => {
                let spread = &document.spreads[i as usize];
                let _ = write!(out, "...{}", spread.name);
                print_directives(out, document, spread.dirs);
            }
            doc::Sel::Inline(i) => {
                let inline = &document.inlines[i as usize];
                out.push_str("...");
                if let Some(cond) = inline.cond {
                    let _ = write!(out, " on {cond}");
                }
                print_directives(out, document, inline.dirs);
                out.push(' ');
                print_set(out, document, inline.set, depth + 1);
            }
        }
        out.push('\n');
    }
    out.push_str(&"  ".repeat(depth));
    out.push('}');
}

fn print_directives(out: &mut String, document: &Doc<'_>, dirs: doc::Range) {
    for dir in document.dirs(dirs) {
        let _ = write!(out, " @{}", dir.name);
        let args = document.args(dir.args);
        for (i, arg) in args.iter().enumerate() {
            out.push_str(if i == 0 { "(" } else { ", " });
            let _ = write!(out, "{}: {}", arg.name, arg.value);
        }
        if !args.is_empty() {
            out.push(')');
        }
    }
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))
}

/// `hive_router anonymize ...`, `args` are whatever comes after `anonymize`.
pub fn run_cli(args: &[String]) -> Result<(), String> {
    let mut key_file = None;
    let mut positional = vec![];
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--key-file" {
            key_file = Some(args.next().ok_or(USAGE)?);
        } else {
            positional.push(arg.as_str());
        }
    }

    // never from argv, it'd show up in `ps` and shell history
    let anonymizer = || -> Result<Anonymizer, String> {
        let hex = match key_file {
            Some(path) => read(Path::new(path))?,
            None => std::env::var(KEY_ENV)
                .map_err(|_| format!("pass --key-file or set {KEY_ENV}\n\n{USAGE}"))?,
        };
        Anonymizer::from_hex(&hex)
    };

    match positional.as_slice() {
        ["keygen"] => println!("{}", Anonymizer::generate_key()?),
        ["supergraph", input] => {
            let sdl = read(Path::new(input))?;
            anonymizer()?.anonymize_supergraph_to(&sdl, &mut std::io::stdout().lock())?
        }
        ["operation", input] => {
            print!(
                "{}",
                anonymizer()?.anonymize_operation(&read(Path::new(input))?)?
            )
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;

    use hive_graphql_doc::doc;
    use hive_graphql_doc::sdl::{self, Def, Kind as TypeKind};

    use super::{is_kept_directive, is_spec, Anonymizer, Kind, KEPT_TYPES};
    use crate::query_planner::fast::FastSchema;
    use crate::query_planner::tests::testkit::build_query_plan_from_sdl;
    use crate::query_planner::utils::parsing::parse_operation;

    fn anonymizer(byte: u8) -> Anonymizer {
        Anonymizer::new([byte; 32])
    }

    fn manifest_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    fn tokens(text: &str) -> HashSet<String> {
        text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .filter(|token| !token.is_empty())
            .map(String::from)
            .collect()
    }

    fn supergraph_fixtures() -> Vec<PathBuf> {
        let mut found = vec![];
        let mut dirs = vec![manifest_dir().join("fixture")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                // bfg is 30MB, way too slow for a debug build
                } else if path.metadata().unwrap().len() < 1_000_000
                    && std::fs::read_to_string(&path).is_ok_and(|sdl| sdl.contains("join__Graph"))
                {
                    found.push(path);
                }
            }
        }
        found.sort();
        found
    }

    // (supergraph, operation) pairs, pulled out of the planner tests so there are plenty
    fn planner_cases() -> Vec<(String, String)> {
        const OPERATION: &str = "parse_operation(";
        const PLAN: &str = "build_query_plan_with_defaults(";
        let mut cases = vec![];
        let dir = manifest_dir().join("src/query_planner/tests");
        for entry in std::fs::read_dir(dir).unwrap() {
            let Ok(source) = std::fs::read_to_string(entry.unwrap().path()) else {
                continue;
            };
            let mut rest = source.as_str();
            while let Some(start) = rest.find(OPERATION) {
                rest = &rest[start + OPERATION.len()..];
                let Some(query) = rest.trim_start().strip_prefix("r#\"") else {
                    continue;
                };
                let Some(end) = query.find("\"#") else {
                    break;
                };
                let after = &query[end..];
                // the plan call has to follow right away, otherwise it's not our pattern
                let Some(plan) = after.find(PLAN).filter(|plan| *plan < 80) else {
                    continue;
                };
                let path = after[plan + PLAN.len()..].trim_start();
                let Some(path) = path.strip_prefix('"').and_then(|p| p.split('"').next()) else {
                    continue;
                };
                cases.push((path.to_string(), query[..end].to_string()));
            }
        }
        // the bigger fixtures (heavy-query, abstract-many-subgraphs, bfg) take ages in a debug build
        for dir in ["", "products-list/"] {
            cases.push((
                format!("fixture/{dir}supergraph.graphql"),
                std::fs::read_to_string(
                    manifest_dir().join(format!("fixture/{dir}operation.graphql")),
                )
                .unwrap(),
            ));
        }
        cases
    }

    // names and strings differ by design, and with them where lines wrap (a wrapped list loses
    // its commas): everything else (requests, nesting, counts) has to match
    fn shape(plan: &str) -> String {
        let mut out = String::with_capacity(plan.len());
        let mut word = false;
        let mut chars = plan.chars();
        while let Some(c) = chars.next() {
            // a string is one token, even an empty one (anonymous strings never are)
            if c == '"' {
                chars.by_ref().take_while(|&c| c != '"').for_each(drop);
                out.push_str("\"s\"");
                word = false;
                continue;
            }
            // subgraph names can have dashes, their anonymous ones don't
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                if !word {
                    out.push('x');
                }
                word = true;
                continue;
            }
            word = false;
            if !c.is_whitespace() && c != ',' {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn plans_keep_their_shape() {
        let cases = planner_cases();
        assert!(
            cases.len() > 100,
            "found only {} planner cases",
            cases.len()
        );
        let anonymizer = anonymizer(7);
        let mut planned = 0;
        for (supergraph, operation) in cases {
            let sdl = std::fs::read_to_string(manifest_dir().join(&supergraph)).unwrap();
            let Ok(expected) = build_query_plan_from_sdl(
                &sdl,
                parse_operation(&operation),
                Default::default(),
                Default::default(),
            ) else {
                continue;
            };
            let anonymous_operation = anonymizer.anonymize_operation(&operation).unwrap();
            let actual = build_query_plan_from_sdl(
                &anonymizer.anonymize_supergraph(&sdl).unwrap(),
                parse_operation(&anonymous_operation),
                Default::default(),
                Default::default(),
            )
            .unwrap_or_else(|err| panic!("{supergraph}\n{operation}\n{err}"));
            assert_eq!(
                shape(&expected.to_string()),
                shape(&actual.to_string()),
                "{supergraph}\n{operation}\n{expected}\n{actual}"
            );

            let allowed = [
                "query",
                "mutation",
                "subscription",
                "fragment",
                "on",
                "true",
                "false",
                "null",
                "__typename",
                "skip",
                "include",
                "if",
                "defer",
                "label",
            ];
            let leaked: Vec<_> = tokens(&anonymous_operation)
                .intersection(&tokens(&operation))
                .filter(|token| {
                    !allowed.contains(&token.as_str()) && !KEPT_TYPES.contains(&token.as_str())
                })
                .cloned()
                .collect();
            assert!(leaked.is_empty(), "{leaked:?} leaked from\n{operation}");
            planned += 1;
        }
        assert!(planned > 100, "planned only {planned} cases");
    }

    #[test]
    fn every_fixture_loads_the_same() {
        let anonymizer = anonymizer(7);
        for path in supergraph_fixtures() {
            let sdl = std::fs::read_to_string(&path).unwrap();
            let Ok(expected) = FastSchema::new(&sdl) else {
                continue;
            };
            let anonymous = anonymizer
                .anonymize_supergraph(&sdl)
                .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            let actual = FastSchema::new(&anonymous)
                .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            let size = |f: &FastSchema<'_>| (f.schema().types.len(), f.schema().fields.len());
            assert_eq!(size(&expected), size(&actual), "{}", path.display());
        }
    }

    #[test]
    fn no_user_names_survive() {
        let anonymizer = anonymizer(7);
        for path in supergraph_fixtures() {
            let sdl = std::fs::read_to_string(&path).unwrap();
            let Ok(document) = sdl::parse(&sdl) else {
                continue;
            };
            // words the spec definitions use on their own, like `name` in `@join__graph(name:)`
            let mut spec_words = HashSet::new();
            let mut user_names = HashSet::new();
            for definition in &document.defs {
                match definition {
                    Def::Directive(d) if is_kept_directive(d.name) => {
                        spec_words.extend(tokens(&definition.to_string()));
                    }
                    Def::Type(e) if e.name == "join__Graph" => {
                        for value in &e.values {
                            user_names.insert(value.name.to_string());
                            for directive in &value.dirs {
                                for (_, value) in &directive.args {
                                    user_names.extend(tokens(&value.to_string()));
                                }
                            }
                        }
                    }
                    Def::Type(t) if is_spec(t.name) => {
                        spec_words.extend(tokens(&definition.to_string()));
                    }
                    Def::Type(t) => {
                        user_names.insert(t.name.to_string());
                        if matches!(t.kind, TypeKind::Object | TypeKind::Interface) {
                            for f in &t.fields {
                                user_names.insert(f.name.to_string());
                                user_names.extend(f.args.iter().map(|a| a.name.to_string()));
                            }
                        }
                        user_names.extend(t.values.iter().map(|v| v.name.to_string()));
                        user_names.extend(t.inputs.iter().map(|f| f.name.to_string()));
                    }
                    _ => {}
                }
            }
            let anonymous = anonymizer.anonymize_supergraph(&sdl).unwrap();
            let output = tokens(&anonymous);
            let mut leaked: Vec<_> = user_names
                .iter()
                .filter(|name| {
                    // `https`, `s`, `invalid` and `graphql` come from the
                    // `https://s-....invalid/graphql` we write,
                    // the rest are SDL keywords
                    // numbers like the `0` in `127.0.0.1` aren't names
                    !name.starts_with(|c: char| c.is_ascii_digit())
                        && output.contains(*name)
                        && !spec_words.contains(*name)
                        && !KEPT_TYPES.contains(&name.as_str())
                        && ![
                            "graphql",
                            "query",
                            "mutation",
                            "subscription",
                            "https",
                            "s",
                            "invalid",
                            "input",
                            "type",
                            "enum",
                            "scalar",
                            "union",
                            "interface",
                            "schema",
                            "directive",
                            "on",
                            "implements",
                            "repeatable",
                        ]
                        .contains(&name.as_str())
                })
                .collect();
            leaked.sort();
            assert!(leaked.is_empty(), "{}: {leaked:?} leaked", path.display());
        }
    }

    // what `@composeDirective` leaves in a supergraph
    #[test]
    fn custom_link_imports_follow_the_directives() {
        let sdl = r#"
            schema
              @link(url: "https://specs.apollo.dev/link/v1.0")
              @link(url: "https://specs.apollo.dev/join/v0.5", for: EXECUTION)
              @link(url: "https://myspecs.dev/custom/v1.2", import: ["@custom", { name: "@other", as: "@renamed" }])
            {
              query: Query
            }

            directive @custom(label: String) on FIELD_DEFINITION | OBJECT
            directive @renamed on FIELD_DEFINITION
            directive @join__graph(name: String!, url: String!) on ENUM_VALUE
            directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

            scalar join__FieldSet
            scalar link__Import
            enum join__Graph { A @join__graph(name: "a", url: "http://a") }
            enum link__Purpose { SECURITY EXECUTION }

            type Query @join__type(graph: A) @custom(label: "secret") {
              product: ID @renamed
            }
        "#;
        let out = anonymizer(1).anonymize_supergraph(sdl).unwrap();
        let custom = anonymizer(1).name(Kind::Directive, "custom");
        let renamed = anonymizer(1).name(Kind::Directive, "renamed");
        assert!(out.contains(&format!("directive @{custom}(")), "{out}");
        assert!(
            out.contains(&format!("import: [\"@{custom}\", {{name: \"@")),
            "{out}"
        );
        assert!(out.contains(&format!("as: \"@{renamed}\"")), "{out}");
        assert!(
            out.contains(".invalid/d_") && out.contains("/v1.2\""),
            "{out}"
        );
        for secret in ["myspecs", "custom", "other", "renamed", "secret"] {
            assert!(!out.contains(secret), "{secret} survived:\n{out}");
        }
    }

    #[test]
    fn unsupported_specs_are_an_error() {
        let header = r#"
            schema
              @link(url: "https://specs.apollo.dev/link/v1.0")
              @link(url: "https://specs.apollo.dev/join/v0.5", for: EXECUTION)
              LINK
            {
              query: Query
            }

            directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION
            directive @join__graph(name: String!, url: String!) on ENUM_VALUE
            directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

            scalar join__DirectiveArguments
            scalar join__FieldSet
            scalar link__Import
            enum join__Graph { A @join__graph(name: "a", url: "http://a") }
            enum link__Purpose { SECURITY EXECUTION }

            type Query @join__type(graph: A) {
              users: [ID] DIRECTIVE
            }
        "#;
        let connect =
            r#"@link(url: "https://specs.apollo.dev/connect/v0.1", import: ["@connect"])"#;
        let join_directive =
            r#"@join__directive(graphs: [A], name: "connect", args: { selection: "id" })"#;
        let anonymize = |link: &str, directive: &str| {
            anonymizer(1)
                .anonymize_supergraph(&header.replace("LINK", link).replace("DIRECTIVE", directive))
        };

        assert!(anonymize("", "").is_ok());
        let err = anonymize(connect, "").unwrap_err();
        assert!(err.contains("specs.apollo.dev/connect/v0.1"), "{err}");
        let err = anonymize("", join_directive).unwrap_err();
        assert!(err.contains("@join__directive"), "{err}");
    }

    // composition imports `@cost` and `@listSize` under the subgraphs' names for them
    #[test]
    fn aliased_spec_directives_follow_the_spec() {
        let sdl = r#"
            schema
              @link(url: "https://specs.apollo.dev/link/v1.0")
              @link(url: "https://specs.apollo.dev/join/v0.5", for: EXECUTION)
              @link(url: "https://specs.apollo.dev/cost/v0.1", import: [{ name: "@cost", as: "@myCost" }, { name: "@listSize", as: "@mySize" }])
            {
              query: Query
            }

            directive @myCost(weight: Int!) on FIELD_DEFINITION | OBJECT
            directive @mySize(assumedSize: Int, slicingArguments: [String!], sizedFields: [String!], requireOneSlicingArgument: Boolean = true) on FIELD_DEFINITION
            directive @join__graph(name: String!, url: String!) on ENUM_VALUE
            directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

            scalar join__FieldSet
            scalar link__Import
            enum join__Graph { A @join__graph(name: "a", url: "http://a") }
            enum link__Purpose { SECURITY EXECUTION }

            type Query @join__type(graph: A) @myCost(weight: 7) {
              products(first: Int): [Product] @mySize(assumedSize: 10, slicingArguments: ["first"], sizedFields: ["items"])
            }

            type Product @join__type(graph: A) {
              items: [ID]
            }
        "#;
        let anonymizer = anonymizer(1);
        let out = anonymizer.anonymize_supergraph(sdl).unwrap();
        let cost = anonymizer.name(Kind::Directive, "myCost");
        let size = anonymizer.name(Kind::Directive, "mySize");
        let first = anonymizer.name(Kind::Argument, "first");
        let items = anonymizer.name(Kind::Field, "items");
        assert!(
            out.contains(&format!(
                r#"import: [{{name: "@cost", as: "@{cost}"}}, {{name: "@listSize", as: "@{size}"}}]"#
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!("directive @{cost}(weight: Int!)")),
            "{out}"
        );
        assert!(out.contains(&format!("@{cost}(weight: 7)")), "{out}");
        assert!(
            out.contains(&format!(
                r#"@{size}(assumedSize: 10, slicingArguments: ["{first}"], sizedFields: ["{items}"])"#
            )),
            "{out}"
        );
        for secret in ["myCost", "mySize"] {
            assert!(!out.contains(secret), "{secret} survived:\n{out}");
        }
    }

    #[test]
    fn same_key_same_output() {
        let sdl =
            std::fs::read_to_string(manifest_dir().join("fixture/supergraph.graphql")).unwrap();
        let operation = "query Q($id: ID!) { user(id: $id) { id name } }";
        assert_eq!(
            anonymizer(1).anonymize_supergraph(&sdl).unwrap(),
            anonymizer(1).anonymize_supergraph(&sdl).unwrap()
        );
        assert_eq!(
            anonymizer(1).anonymize_operation(operation).unwrap(),
            anonymizer(1).anonymize_operation(operation).unwrap()
        );
        let one = anonymizer(1).anonymize_operation(operation).unwrap();
        let two = anonymizer(2).anonymize_operation(operation).unwrap();
        assert!(tokens(&one)
            .intersection(&tokens(&two))
            .all(|token| ["query", "ID"].contains(&token.as_str())));
        assert!(doc::parse(&one).is_ok());

        let key = Anonymizer::generate_key().unwrap();
        assert_eq!(key.len(), 64);
        assert!(Anonymizer::from_hex(&key).is_ok());
        assert!(Anonymizer::from_hex("abc").is_err());
    }
}
