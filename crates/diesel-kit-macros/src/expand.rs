//! Semantic checks that can point at a token, and code generation.
//!
//! The expansion is a chain of calls to the builders in `diesel_kit::model`. Checks that need the whole model
//! (uniqueness of referenced columns, name collisions across kinds, ...) stay in `Model::validate`; this module only
//! reports what can be located in the source: syntax of options, unknown types, duplicates, and references to columns
//! and tables of the same invocation.

use std::collections::{HashMap, HashSet};

use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::spanned::Spanned;
use syn::{Attribute, Expr, ExprLit, Lit, Meta};

use crate::parse::{Arg, Chain, Input, Item, Name, Opt, QName, Seg, Table, TableItem};

const PUBLIC: &str = "public";
const M: &str = "::diesel_kit::model";

const BUILTIN_TYPES: &[&str] = &[
    "smallint",
    "int2",
    "integer",
    "int",
    "int4",
    "bigint",
    "int8",
    "numeric",
    "decimal",
    "real",
    "float4",
    "double",
    "double_precision",
    "float8",
    "boolean",
    "bool",
    "text",
    "varchar",
    "char",
    "uuid",
    "date",
    "time",
    "timetz",
    "timestamp",
    "timestamptz",
    "interval",
    "bytea",
    "json",
    "jsonb",
    "inet",
    "cidr",
    "custom",
];

const ACTIONS: &[&str] = &[
    "no_action",
    "restrict",
    "cascade",
    "set_null",
    "set_default",
];

fn path(tail: &str) -> TokenStream {
    let full = format!("{M}::{tail}");
    full.parse().unwrap_or_default()
}

type Key = (String, String);

#[derive(Default)]
struct Cx {
    errors: Vec<syn::Error>,
    schemas: Vec<String>,
    aliases: HashMap<String, String>,
    enums: HashSet<Key>,
    /// Columns of every table of the invocation, in declaration order.
    tables: HashMap<Key, Vec<String>>,
    /// Reusable column groups (`columns name { .. }`).
    fragments: HashMap<String, Vec<TableItem>>,
    /// Table entries with `..fragment` includes expanded.
    flat: HashMap<Key, Vec<TableItem>>,
}

/// Expands the macro input, or returns every error found.
pub fn expand(input: &Input) -> Result<TokenStream, syn::Error> {
    let mut cx = Cx::default();
    cx.collect(input);
    let mut parts = Vec::new();
    for item in &input.items {
        if let Some(tokens) = cx.item(item) {
            parts.push(tokens);
        }
    }
    let mut errors = cx.errors.into_iter();
    if let Some(mut first) = errors.next() {
        for e in errors {
            first.combine(e);
        }
        return Err(first);
    }
    // Statements, not one chained expression: the chain makes rustc's time and memory grow faster than the schema
    // (and, in debug builds, the stack frame with it). Each table is built by its own function.
    let model = path("Model");
    Ok(quote! {{
        #[allow(unused_mut)]
        let mut __dk = #model::new();
        #(#parts)*
        __dk
    }})
}

fn key(q: &QName) -> Key {
    (
        q.schema
            .as_ref()
            .map_or_else(|| PUBLIC.to_owned(), |s| s.text.clone()),
        q.name.text.clone(),
    )
}

fn object_name(k: &Key) -> TokenStream {
    let (schema, name) = k;
    let on = path("ObjectName");
    quote! { #on::new(#schema, #name) }
}

impl Cx {
    fn error(&mut self, span: Span, message: impl std::fmt::Display) {
        self.errors.push(syn::Error::new(span, message));
    }

    // ---- pass 1: names that other items refer to -------------------------------------------------------------

    fn collect(&mut self, input: &Input) {
        let mut taken: HashMap<Key, Span> = HashMap::new();
        // Schemas first: `schema billing;` may come after the items that use it.
        for item in &input.items {
            if let Item::Schema(name) = item {
                if self.schemas.contains(&name.text) {
                    self.error(
                        name.span,
                        format!("schema `{}` is declared twice", name.text),
                    );
                }
                self.schemas.push(name.text.clone());
            }
        }
        for item in &input.items {
            if let Item::Fragment { name, items } = item
                && self
                    .fragments
                    .insert(name.text.clone(), items.clone())
                    .is_some()
            {
                self.error(
                    name.span,
                    format!("columns `{}` are declared twice", name.text),
                );
            }
        }
        for item in &input.items {
            match item {
                Item::TypeAlias { name, sql } => {
                    self.reject_builtin(name);
                    if self
                        .aliases
                        .insert(name.text.clone(), sql.value())
                        .is_some()
                    {
                        self.error(name.span, format!("type `{}` is declared twice", name.text));
                    }
                }
                Item::Enum { name, .. } => {
                    self.reject_builtin(&name.name);
                    self.claim(&mut taken, name, "enum");
                    self.enums.insert(key(name));
                }
                Item::Sequence { name, .. } => self.claim(&mut taken, name, "sequence"),
                Item::Table(table) => {
                    self.claim(&mut taken, &table.name, "table");
                    let mut columns: Vec<String> = Vec::new();
                    let mut spans: HashMap<String, Span> = HashMap::new();
                    let flat = self.flatten(&table.items, false);
                    for entry in &flat {
                        let TableItem::Column { name, .. } = entry else {
                            continue;
                        };
                        if let Some(first) = spans.get(&name.text) {
                            self.error(name.span, format!("duplicate column `{}`", name.text));
                            self.error(*first, "first defined here");
                        } else {
                            spans.insert(name.text.clone(), name.span);
                            columns.push(name.text.clone());
                        }
                    }
                    self.tables.insert(key(&table.name), columns);
                    self.flat.insert(key(&table.name), flat);
                }
                Item::Schema(_) | Item::Raw { .. } | Item::Fragment { .. } => {}
            }
        }
    }

    /// Replaces `..fragment` entries by the fragment's items. Fragments cannot include fragments.
    fn flatten(&mut self, items: &[TableItem], in_fragment: bool) -> Vec<TableItem> {
        let mut out = Vec::new();
        for item in items {
            let TableItem::Include(name) = item else {
                out.push(item.clone());
                continue;
            };
            if in_fragment {
                self.error(name.span, "a `columns` group cannot include another group");
            } else if let Some(items) = self.fragments.get(&name.text).cloned() {
                out.extend(self.flatten(&items, true));
            } else {
                let mut known: Vec<&str> = self.fragments.keys().map(String::as_str).collect();
                known.sort_unstable();
                let message = format!(
                    "unknown `columns` group `{}`; declared: {}",
                    name.text,
                    known.join(", ")
                );
                self.error(name.span, message);
            }
        }
        out
    }

    fn reject_builtin(&mut self, name: &Name) {
        if BUILTIN_TYPES.contains(&name.text.as_str()) {
            self.error(
                name.span,
                format!("`{}` is a built-in type name; pick another name", name.text),
            );
        }
    }

    /// Tables, enums and sequences share one PostgreSQL namespace.
    fn claim(&mut self, taken: &mut HashMap<Key, Span>, q: &QName, what: &str) {
        self.check_schema(q);
        if let Some(first) = taken.insert(key(q), q.name.span) {
            self.error(
                q.name.span,
                format!(
                    "`{}` is already used by another table, enum or sequence",
                    q.name.text
                ),
            );
            self.error(first, format!("first defined here (this {what} clashes)"));
        }
    }

    fn check_schema(&mut self, q: &QName) {
        if let Some(schema) = &q.schema
            && schema.text != PUBLIC
            && !self.schemas.contains(&schema.text)
        {
            let message = format!(
                "schema `{}` is not declared; add `schema {};`",
                schema.text, schema.text
            );
            self.error(schema.span, message);
        }
    }

    // ---- argument helpers -----------------------------------------------------------------------------------

    /// The arguments of a method call, checking their count.
    fn call<'a>(&mut self, seg: &'a Seg, min: usize, max: usize) -> Option<&'a [Arg]> {
        let Some((args, span)) = &seg.args else {
            self.error(
                seg.name.span,
                format!("`{0}` is a method: write `{0}()`", seg.name.text),
            );
            return None;
        };
        if args.len() < min || args.len() > max {
            let expected = if min == max {
                min.to_string()
            } else {
                format!("{min} to {max}")
            };
            let message = format!(
                "`{}` takes {expected} argument(s), found {}",
                seg.name.text,
                args.len()
            );
            self.error(*span, message);
            return None;
        }
        Some(args)
    }

    fn string(&mut self, arg: &Arg) -> Option<String> {
        if let Arg::Str(s) = arg {
            Some(s.value())
        } else {
            self.error(
                arg.span(),
                format!("expected a string, found {}", arg.describe()),
            );
            None
        }
    }

    fn integer(&mut self, arg: &Arg) -> Option<i64> {
        if let Arg::Int(n, _) = arg {
            Some(*n)
        } else {
            self.error(
                arg.span(),
                format!("expected an integer, found {}", arg.describe()),
            );
            None
        }
    }

    fn small(&mut self, arg: &Arg, what: &str) -> Option<u32> {
        let n = self.integer(arg)?;
        let value = u32::try_from(n).ok();
        if value.is_none() {
            self.error(
                arg.span(),
                format!("{what} must be a non-negative 32-bit integer"),
            );
        }
        value
    }

    /// A bare name or a string literal.
    fn name(&mut self, arg: &Arg) -> Option<Name> {
        match arg {
            Arg::Str(s) => Some(Name {
                text: s.value(),
                span: s.span(),
            }),
            Arg::Chain(c) => {
                if let Some([one]) = c.plain_path().as_deref() {
                    Some((*one).clone())
                } else {
                    self.error(arg.span(), "expected a single name");
                    None
                }
            }
            _ => {
                self.error(
                    arg.span(),
                    format!("expected a name, found {}", arg.describe()),
                );
                None
            }
        }
    }

    fn list<'a>(&mut self, arg: &'a Arg) -> Option<&'a [Arg]> {
        if let Arg::List(items, _) = arg {
            Some(items)
        } else {
            self.error(
                arg.span(),
                format!("expected a list in brackets, found {}", arg.describe()),
            );
            None
        }
    }

    /// `[a, b]` of column names, each of which must exist in `columns` when given.
    fn column_names(
        &mut self,
        arg: &Arg,
        columns: Option<&[String]>,
        owner: &str,
    ) -> Option<Vec<String>> {
        let items = self.list(arg)?;
        if items.is_empty() {
            self.error(arg.span(), "the list of columns is empty");
        }
        let mut out = Vec::new();
        for item in items {
            let name = self.name(item)?;
            if let Some(columns) = columns
                && !columns.contains(&name.text)
            {
                let message = format!(
                    "unknown column `{}` in {owner}; it has: {}",
                    name.text,
                    columns.join(", ")
                );
                self.error(name.span, message);
            }
            out.push(name.text);
        }
        Some(out)
    }

    fn flag(&mut self, opt: &Opt) -> bool {
        if opt.value.is_some() {
            self.error(
                opt.key.span,
                format!("`{}` is a flag and takes no value", opt.key.text),
            );
        }
        true
    }

    fn opt_value<'a>(&mut self, opt: &'a Opt) -> Option<&'a Arg> {
        if opt.value.is_none() {
            self.error(
                opt.key.span,
                format!("`{0}` needs a value: `{0} = ...`", opt.key.text),
            );
        }
        opt.value.as_ref()
    }

    fn opt_int(&mut self, opt: &Opt) -> Option<i64> {
        let arg = self.opt_value(opt)?;
        self.integer(arg)
    }

    // ---- items ------------------------------------------------------------------------------------------------

    fn item(&mut self, item: &Item) -> Option<TokenStream> {
        match item {
            Item::Schema(name) => {
                let s = &name.text;
                Some(quote! { __dk.schemas.push(::std::string::String::from(#s)); })
            }
            Item::TypeAlias { .. } | Item::Fragment { .. } => None,
            Item::Enum {
                attrs,
                name,
                values,
            } => {
                let renamed = self.attrs(attrs, &["renamed_from"]).renamed_from;
                let on = object_name(&key(name));
                let enum_ty = path("Enum");
                let labels: Vec<String> = values.iter().map(syn::LitStr::value).collect();
                let renamed = renamed.map(|r| quote! { .renamed_from(#r) });
                Some(quote! { __dk.enums.push(#enum_ty::new(#on, [#(#labels),*])#renamed); })
            }
            Item::Sequence { name, opts } => Some(self.sequence(name, opts)),
            Item::Table(table) => Some(self.table(table)),
            Item::Raw { name, opts } => self.raw(name, opts),
        }
    }

    fn attrs(&mut self, attrs: &[Attribute], allowed: &[&str]) -> Attrs {
        let mut out = Attrs::default();
        for attr in attrs {
            let ident = attr
                .path()
                .get_ident()
                .map(ToString::to_string)
                .unwrap_or_default();
            if !allowed.contains(&ident.as_str()) {
                let message = format!("unknown attribute; expected one of: {}", allowed.join(", "));
                self.error(attr.span(), message);
                continue;
            }
            match (&attr.meta, ident.as_str()) {
                (Meta::NameValue(nv), "renamed_from") => {
                    if let Expr::Lit(ExprLit {
                        lit: Lit::Str(s), ..
                    }) = &nv.value
                    {
                        out.renamed_from = Some(s.value());
                    } else {
                        self.error(attr.span(), "write `#[renamed_from = \"old_name\"]`");
                    }
                }
                (Meta::Path(_), "row_level_security") => out.rls = true,
                _ => self.error(attr.span(), format!("malformed `{ident}` attribute")),
            }
        }
        out
    }

    fn sequence(&mut self, name: &QName, opts: &[Opt]) -> TokenStream {
        self.check_schema(name);
        let mut calls = Vec::new();
        for opt in opts {
            let call = match opt.key.text.as_str() {
                "cycle" => self.flag(opt).then(|| quote! { .cycle() }),
                key @ ("start" | "increment" | "min_value" | "max_value" | "cache") => {
                    let method: TokenStream = key.parse().unwrap_or_default();
                    self.opt_int(opt).map(|n| quote! { .#method(#n) })
                }
                other => {
                    let message = format!(
                        "unknown sequence option `{other}`; expected start, increment, min_value, max_value, cache or cycle"
                    );
                    self.error(opt.key.span, message);
                    None
                }
            };
            calls.extend(call);
        }
        let on = object_name(&key(name));
        let seq = path("Sequence");
        quote! { __dk.sequences.push(#seq::new(#on) #(#calls)*); }
    }

    fn raw(&mut self, name: &QName, opts: &[Opt]) -> Option<TokenStream> {
        self.check_schema(name);
        let (mut kind, mut create, mut drop) = (None, None, None);
        let mut depends = Vec::new();
        for opt in opts {
            match opt.key.text.as_str() {
                "kind" => kind = self.raw_kind(opt),
                "create" => create = self.opt_value(opt).and_then(|a| self.string(a)),
                "drop" => drop = self.opt_value(opt).and_then(|a| self.string(a)),
                "depends_on" => {
                    depends = self
                        .opt_value(opt)
                        .map(|a| self.dependencies(a))
                        .unwrap_or_default();
                }
                other => {
                    let message = format!(
                        "unknown option `{other}`; expected kind, create, drop or depends_on"
                    );
                    self.error(opt.key.span, message);
                }
            }
        }
        let Some(create) = create else {
            self.error(name.name.span, "a raw object needs `create = \"SQL\"`");
            return None;
        };
        let on = object_name(&key(name));
        let (object, kind_ty) = (path("SqlObject"), path("SqlObjectKind"));
        let kind = kind.map_or_else(|| quote! { #kind_ty::Other }, |k| quote! { #kind_ty::#k });
        let drop = drop.map(|d| quote! { .drop_sql(#d) });
        Some(
            quote! { __dk.objects.push(#object::new(#on, #kind, #create)#drop.depends_on([#(#depends),*])); },
        )
    }

    fn raw_kind(&mut self, opt: &Opt) -> Option<TokenStream> {
        let arg = self.opt_value(opt)?;
        let name = self.name(arg)?;
        let variant = match name.text.as_str() {
            "function" => "Function",
            "trigger" => "Trigger",
            "policy" => "Policy",
            "grant" => "Grant",
            "view" => "View",
            "extension" => "Extension",
            "other" => "Other",
            other => {
                let message = format!(
                    "unknown kind `{other}`; expected function, trigger, policy, grant, view, extension or other"
                );
                self.error(name.span, message);
                return None;
            }
        };
        variant.parse().ok()
    }

    /// `[table, schema.table, "name"]` -> object names.
    fn dependencies(&mut self, arg: &Arg) -> Vec<TokenStream> {
        let Some(items) = self.list(arg) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in items {
            let Arg::Chain(chain) = item else {
                self.error(
                    item.span(),
                    format!(
                        "expected a table, enum, sequence or object name, found {}",
                        item.describe()
                    ),
                );
                continue;
            };
            match chain.plain_path().as_deref() {
                Some([n]) => out.push(object_name(&(PUBLIC.to_owned(), n.text.clone()))),
                Some([s, n]) => out.push(object_name(&(s.text.clone(), n.text.clone()))),
                _ => self.error(item.span(), "expected `name` or `schema.name`"),
            }
        }
        out
    }

    // ---- tables -----------------------------------------------------------------------------------------------

    fn table(&mut self, table: &Table) -> TokenStream {
        let attrs = self.attrs(&table.attrs, &["renamed_from", "row_level_security"]);
        let k = key(&table.name);
        let columns = self.tables.get(&k).cloned().unwrap_or_default();
        let mut t = TableOut::default();
        let items = self.flat.get(&k).cloned().unwrap_or_default();
        for entry in &items {
            match entry {
                TableItem::Column { name, chain } => self.column(&mut t, name, chain),
                TableItem::Constraint(chain) => self.constraint(&mut t, &columns, chain),
                TableItem::Include(_) => {}
            }
        }
        let primary = match t.primary_keys.as_slice() {
            [] => None,
            [(tokens, _, cols)] => Some((tokens.clone(), cols.clone())),
            [(_, first, _), (_, second, _), ..] => {
                self.error(
                    *second,
                    "a table has one primary key; list all columns in one `primary_key([...])`",
                );
                self.error(*first, "first primary key");
                None
            }
        };
        let (table_ty, on) = (path("Table"), object_name(&k));
        // PostgreSQL makes the columns of a table-level primary key NOT NULL.
        let key_columns: HashSet<String> = primary.iter().flat_map(|(_, c)| c.clone()).collect();
        let cols = t.columns.iter().map(|c| {
            let (expr, not_null) = (
                &c.expr,
                key_columns
                    .contains(&c.name)
                    .then(|| quote! { .not_null() }),
            );
            quote! { __t.columns.push(#expr #not_null); }
        });
        let (uniques, fks, indexes, checks) = (&t.uniques, &t.fks, &t.indexes, &t.checks);
        let primary = primary.map(|(p, _)| quote! { __t = __t.primary_key(#p); });
        let renamed = attrs
            .renamed_from
            .map(|r| quote! { __t = __t.renamed_from(#r); });
        let rls = attrs
            .rls
            .then(|| quote! { __t = __t.row_level_security(); });
        quote! {
            __dk.tables.push({
                #[inline(never)]
                fn __table() -> #table_ty {
                    let mut __t = #table_ty::new(#on);
                    #renamed
                    #rls
                    #(#cols)*
                    #primary
                    #(__t = __t.unique(#uniques);)*
                    #(__t = __t.foreign_key(#fks);)*
                    #(__t = __t.index(#indexes);)*
                    #(__t = __t.check(#checks);)*
                    __t
                }
                __table()
            });
        }
    }

    #[allow(clippy::too_many_lines)] // one flat `match` over the column methods reads better than split helpers
    fn column(&mut self, t: &mut TableOut, name: &Name, chain: &Chain) {
        let Some(head) = chain.segs.iter().position(|s| s.args.is_some()) else {
            self.error(
                chain.span(),
                "expected a column type such as `text()` or `numeric(18, 4)`",
            );
            return;
        };
        let prefix = match &chain.segs[..head] {
            [] => None,
            [schema] => Some(schema.name.clone()),
            [first, ..] => {
                self.error(first.name.span, "expected `type()` or `schema.type()`");
                return;
            }
        };
        let (Some(head_seg), methods) = (chain.segs.get(head), &chain.segs[head + 1..]) else {
            return;
        };
        let Some(mut ty) = self.sql_type(prefix.as_ref(), head_seg) else {
            return;
        };

        let col_name = &name.text;
        let mut mods: Vec<TokenStream> = Vec::new();
        let (mut not_null, mut pk, mut unique) = (false, false, false);
        let mut seen: Vec<&str> = Vec::new();
        let mut fk: Option<FkAcc> = None;
        for m in methods {
            let method = m.name.text.as_str();
            if EXCLUSIVE.contains(&method)
                && let Some(other) = seen.iter().find(|s| EXCLUSIVE.contains(s))
            {
                let message = format!(
                    "`{method}` conflicts with `{other}`: a column has only one of default, generated and identity"
                );
                self.error(m.name.span, message);
                continue;
            }
            match method {
                "not_null" => not_null |= self.call(m, 0, 0).is_some(),
                "primary_key" => pk |= self.call(m, 0, 0).is_some(),
                "unique" => unique |= self.call(m, 0, 0).is_some(),
                "array" => {
                    if self.call(m, 0, 0).is_some() {
                        ty = quote! { #ty.array() };
                    }
                }
                "default" => {
                    if let Some([arg]) = self.call(m, 1, 1)
                        && let Some(lit) = self.literal(arg)
                    {
                        mods.push(quote! { .default_literal(#lit) });
                    }
                }
                "default_sql" | "generated_always_as" | "renamed_from" => {
                    if let Some([arg]) = self.call(m, 1, 1)
                        && let Some(text) = self.string(arg)
                    {
                        let call: TokenStream = method.parse().unwrap_or_default();
                        mods.push(quote! { .#call(#text) });
                    }
                }
                "identity_always" | "identity_by_default" => {
                    if self.call(m, 0, 0).is_some() {
                        let (kind, variant) = (
                            path("IdentityKind"),
                            if method == "identity_always" {
                                "Always"
                            } else {
                                "ByDefault"
                            },
                        );
                        let variant: TokenStream = variant.parse().unwrap_or_default();
                        mods.push(quote! { .identity(#kind::#variant) });
                    }
                }
                "references" => {
                    if let Some([arg]) = self.call(m, 1, 1) {
                        fk = self.column_reference(arg);
                    }
                }
                "fk_name" => match fk.as_mut() {
                    Some(acc) => {
                        if let Some([arg]) = self.call(m, 1, 1) {
                            acc.name = self.string(arg);
                        }
                    }
                    None => self.error(
                        m.name.span,
                        "`fk_name` applies to a preceding `references(..)`",
                    ),
                },
                _ if FK_METHODS.contains(&method) => match fk.as_mut() {
                    Some(acc) => self.fk_method(acc, m),
                    None => self.error(
                        m.name.span,
                        format!("`{method}` applies to a preceding `references(..)`"),
                    ),
                },
                _ => {
                    let message = format!(
                        "unknown column method `{method}`; expected one of: {COLUMN_METHODS}"
                    );
                    self.error(m.name.span, message);
                }
            }
            seen.push(method);
        }
        if pk || not_null {
            mods.insert(0, quote! { .not_null() });
        }
        let (column_ty, pk_ty, unique_ty) = (path("Column"), path("PrimaryKey"), path("Unique"));
        t.columns.push(ColOut {
            name: col_name.clone(),
            expr: quote! { #column_ty::new(#col_name, #ty) #(#mods)* },
        });
        if pk {
            t.primary_keys.push((
                quote! { #pk_ty::new([#col_name]) },
                name.span,
                vec![col_name.clone()],
            ));
        }
        if unique {
            t.uniques.push(quote! { #unique_ty::new([#col_name]) });
        }
        if let Some(acc) = fk {
            t.fks
                .push(Self::finish_fk(&acc, std::slice::from_ref(col_name)));
        }
    }

    fn literal(&mut self, arg: &Arg) -> Option<TokenStream> {
        let lit = path("Literal");
        match arg {
            Arg::Str(s) => {
                let v = s.value();
                Some(quote! { #lit::Text(#v.to_owned()) })
            }
            Arg::Int(n, _) => Some(quote! { #lit::Int(#n) }),
            Arg::Float(f, _) => Some(quote! { #lit::Number(#f.to_owned()) }),
            Arg::Bool(b, _) => Some(quote! { #lit::Bool(#b) }),
            _ => {
                self.error(arg.span(), format!("a default must be a string, number or boolean, found {}; use `default_sql(\"..\")` for expressions", arg.describe()));
                None
            }
        }
    }

    fn sql_type(&mut self, prefix: Option<&Name>, seg: &Seg) -> Option<TokenStream> {
        let ty = path("SqlType");
        let name = seg.name.text.as_str();
        let args = seg.args();
        if prefix.is_none() && BUILTIN_TYPES.contains(&name) {
            return self.builtin(&ty, seg);
        }
        if !args.is_empty() {
            self.error(seg.name.span, format!("`{name}` takes no arguments"));
            return None;
        }
        if prefix.is_none()
            && let Some(sql) = self.aliases.get(name)
        {
            return Some(quote! { #ty::Custom(#sql.to_owned()) });
        }
        let k = (
            prefix.map_or_else(|| PUBLIC.to_owned(), |p| p.text.clone()),
            name.to_owned(),
        );
        if self.enums.contains(&k) {
            let on = object_name(&k);
            return Some(quote! { #ty::Enum(#on) });
        }
        let message = format!(
            "unknown type `{name}`: expected a built-in type ({}), `custom(\"sql\")`, or an enum or `type` alias declared in this schema{}",
            BUILTIN_TYPES.join(", "),
            if prefix.is_none() {
                " (qualify enums outside `public` as `schema.name()`)"
            } else {
                ""
            },
        );
        self.error(seg.name.span, message);
        None
    }

    fn builtin(&mut self, ty: &TokenStream, seg: &Seg) -> Option<TokenStream> {
        let name = seg.name.text.as_str();
        let simple = |variant: &str| -> Option<TokenStream> {
            let v: TokenStream = variant.parse().ok()?;
            Some(quote! { #ty::#v })
        };
        let (min, max) = match name {
            "numeric" | "decimal" => (0, 2),
            "varchar" | "char" | "time" | "timetz" | "timestamp" | "timestamptz" | "interval" => {
                (0, 1)
            }
            "custom" => (1, 1),
            _ => (0, 0),
        };
        let args = self.call(seg, min, max)?;
        let mut numbers = Vec::new();
        let mut scale = None;
        for (i, arg) in args.iter().enumerate().filter(|_| name != "custom") {
            if i == 1 && matches!(name, "numeric" | "decimal") {
                let n = self.integer(arg)?;
                let Ok(n) = i32::try_from(n) else {
                    self.error(arg.span(), "the scale must be a 32-bit integer");
                    return None;
                };
                scale = Some(n);
            } else {
                numbers.push(self.small(arg, "a type parameter")?);
            }
        }
        let opt = |i: usize| {
            numbers
                .get(i)
                .map_or_else(|| quote! { None }, |n| quote! { Some(#n) })
        };
        match name {
            "smallint" | "int2" => simple("SmallInt"),
            "integer" | "int" | "int4" => simple("Integer"),
            "bigint" | "int8" => simple("BigInt"),
            "numeric" | "decimal" => {
                let (p, s) = (
                    opt(0),
                    scale.map_or_else(|| quote! { None }, |n| quote! { Some(#n) }),
                );
                Some(quote! { #ty::Numeric { precision: #p, scale: #s } })
            }
            "real" | "float4" => simple("Real"),
            "double" | "double_precision" | "float8" => simple("DoublePrecision"),
            "boolean" | "bool" => simple("Boolean"),
            "text" => simple("Text"),
            "varchar" => {
                let n = opt(0);
                Some(quote! { #ty::Varchar(#n) })
            }
            "char" => {
                let n = opt(0);
                Some(quote! { #ty::Char(#n) })
            }
            "uuid" => simple("Uuid"),
            "date" => simple("Date"),
            "time" | "timetz" | "timestamp" | "timestamptz" => {
                let p = opt(0);
                let tz = name.ends_with("tz");
                let variant: TokenStream = if name.starts_with("timestamp") {
                    "Timestamp"
                } else {
                    "Time"
                }
                .parse()
                .ok()?;
                Some(quote! { #ty::#variant { precision: #p, with_time_zone: #tz } })
            }
            "interval" => {
                let p = opt(0);
                Some(quote! { #ty::Interval { precision: #p } })
            }
            "bytea" => simple("Bytea"),
            "json" => simple("Json"),
            "jsonb" => simple("Jsonb"),
            "inet" => simple("Inet"),
            "cidr" => simple("Cidr"),
            _ => {
                let sql = self.string(args.first()?)?;
                Some(quote! { #ty::Custom(#sql.to_owned()) })
            }
        }
    }

    // ---- foreign keys -----------------------------------------------------------------------------------------

    /// Checks that `table` and the columns exist in this invocation.
    fn check_target(&mut self, target: &Key, span: Span, columns: &[Name]) {
        let Some(known) = self.tables.get(target).cloned() else {
            let mut tables: Vec<String> = self
                .tables
                .keys()
                .map(|(s, n)| {
                    if s == PUBLIC {
                        n.clone()
                    } else {
                        format!("{s}.{n}")
                    }
                })
                .collect();
            tables.sort();
            let shown = if target.0 == PUBLIC {
                target.1.clone()
            } else {
                format!("{}.{}", target.0, target.1)
            };
            let message = format!(
                "foreign key references unknown table `{shown}`; this schema has: {}",
                tables.join(", ")
            );
            self.error(span, message);
            return;
        };
        for c in columns.iter().filter(|c| !known.contains(&c.text)) {
            let message = format!(
                "table `{}` has no column `{}`; it has: {}",
                target.1,
                c.text,
                known.join(", ")
            );
            self.error(c.span, message);
        }
    }

    /// `table.column` or `schema.table.column`.
    fn column_reference(&mut self, arg: &Arg) -> Option<FkAcc> {
        let Arg::Chain(chain) = arg else {
            self.error(
                arg.span(),
                format!("expected `table.column`, found {}", arg.describe()),
            );
            return None;
        };
        let (target, column) = match chain.plain_path().as_deref() {
            Some([t, c]) => ((PUBLIC.to_owned(), t.text.clone()), (*c).clone()),
            Some([s, t, c]) => ((s.text.clone(), t.text.clone()), (*c).clone()),
            _ => {
                self.error(
                    arg.span(),
                    "expected `table.column` or `schema.table.column`",
                );
                return None;
            }
        };
        self.check_target(&target, arg.span(), std::slice::from_ref(&column));
        Some(FkAcc {
            target,
            referenced: vec![column.text],
            ..FkAcc::default()
        })
    }

    fn fk_method(&mut self, acc: &mut FkAcc, m: &Seg) {
        let action = path("ReferentialAction");
        match m.name.text.as_str() {
            "on_delete" | "on_update" => {
                let Some([arg]) = self.call(m, 1, 1) else {
                    return;
                };
                let Some(name) = self.name(arg) else { return };
                let Some(variant) = ACTIONS.iter().position(|a| *a == name.text) else {
                    let message = format!(
                        "unknown action `{}`; expected one of: {}",
                        name.text,
                        ACTIONS.join(", ")
                    );
                    self.error(name.span, message);
                    return;
                };
                let variant: TokenStream =
                    ["NoAction", "Restrict", "Cascade", "SetNull", "SetDefault"][variant]
                        .parse()
                        .unwrap_or_default();
                let tokens = quote! { #action::#variant };
                if m.name.text == "on_delete" {
                    acc.on_delete = Some(tokens);
                } else {
                    acc.on_update = Some(tokens);
                }
            }
            "deferrable" => {
                if self.call(m, 0, 0).is_some() && acc.deferral.is_none() {
                    acc.deferral = Some("InitiallyImmediate");
                }
            }
            _ => {
                if self.call(m, 0, 0).is_some() {
                    acc.deferral = Some("InitiallyDeferred");
                }
            }
        }
    }

    fn finish_fk(acc: &FkAcc, columns: &[String]) -> TokenStream {
        let (fk_ty, deferral_ty) = (path("ForeignKey"), path("Deferral"));
        let target = object_name(&acc.target);
        let referenced = &acc.referenced;
        let name = acc.name.as_ref().map(|n| quote! { .named(#n) });
        let on_delete = acc.on_delete.as_ref().map(|a| quote! { .on_delete(#a) });
        let on_update = acc.on_update.as_ref().map(|a| quote! { .on_update(#a) });
        let deferral = acc.deferral.map(|d| {
            let d: TokenStream = d.parse().unwrap_or_default();
            quote! { .deferrable(#deferral_ty::#d) }
        });
        quote! { #fk_ty::new([#(#columns),*], #target, [#(#referenced),*]) #name #on_delete #on_update #deferral }
    }

    // ---- table-level entries ----------------------------------------------------------------------------------

    fn constraint(&mut self, t: &mut TableOut, columns: &[String], chain: &Chain) {
        let (Some(head), methods) = (chain.segs.first(), chain.segs.get(1..).unwrap_or_default())
        else {
            return;
        };
        let owner = "this table";
        match head.name.text.as_str() {
            "primary_key" | "unique" => {
                let Some([arg]) = self.call(head, 1, 1) else {
                    return;
                };
                let Some(cols) = self.column_names(arg, Some(columns), owner) else {
                    return;
                };
                let is_pk = head.name.text == "primary_key";
                let ty = path(if is_pk { "PrimaryKey" } else { "Unique" });
                let mut tokens = quote! { #ty::new([#(#cols),*]) };
                for m in methods {
                    match m.name.text.as_str() {
                        "name" => {
                            if let Some([a]) = self.call(m, 1, 1)
                                && let Some(n) = self.string(a)
                            {
                                tokens = quote! { #tokens.named(#n) };
                            }
                        }
                        "nulls_not_distinct" if !is_pk => {
                            if self.call(m, 0, 0).is_some() {
                                tokens = quote! { #tokens.nulls_not_distinct() };
                            }
                        }
                        other => {
                            let allowed = if is_pk {
                                "name"
                            } else {
                                "name, nulls_not_distinct"
                            };
                            self.error(
                                m.name.span,
                                format!("unknown method `{other}`; expected one of: {allowed}"),
                            );
                        }
                    }
                }
                if is_pk {
                    t.primary_keys.push((tokens, head.name.span, cols));
                } else {
                    t.uniques.push(tokens);
                }
            }
            "check" => {
                let Some([n, e]) = self.call(head, 2, 2) else {
                    return;
                };
                if let (Some(name), Some(expr)) = (self.string(n), self.string(e)) {
                    let ty = path("Check");
                    t.checks.push(quote! { #ty::new(#name, #expr) });
                }
                if let Some(m) = methods.first() {
                    self.error(m.name.span, "`check` takes no methods");
                }
            }
            "foreign_key" => self.table_fk(t, columns, head, methods),
            "index" => self.index(t, columns, head, methods),
            other => {
                let message = format!(
                    "unknown table entry `{other}`; expected primary_key, unique, foreign_key, index or check (columns are written `name: type()`)"
                );
                self.error(head.name.span, message);
            }
        }
    }

    fn table_fk(&mut self, t: &mut TableOut, columns: &[String], head: &Seg, methods: &[Seg]) {
        let Some([arg]) = self.call(head, 1, 1) else {
            return;
        };
        let Some(cols) = self.column_names(arg, Some(columns), "this table") else {
            return;
        };
        let mut acc: Option<FkAcc> = None;
        for m in methods {
            let method = m.name.text.as_str();
            match (method, acc.as_mut()) {
                ("references", None) => {
                    let Some([table, list]) = self.call(m, 2, 2) else {
                        continue;
                    };
                    let Arg::Chain(chain) = table else {
                        self.error(
                            table.span(),
                            format!("expected a table name, found {}", table.describe()),
                        );
                        continue;
                    };
                    let target = match chain.plain_path().as_deref() {
                        Some([n]) => (PUBLIC.to_owned(), n.text.clone()),
                        Some([s, n]) => (s.text.clone(), n.text.clone()),
                        _ => {
                            self.error(table.span(), "expected `table` or `schema.table`");
                            continue;
                        }
                    };
                    let Some(items) = self.list(list) else {
                        continue;
                    };
                    let names: Vec<Name> = items.iter().filter_map(|i| self.name(i)).collect();
                    self.check_target(&target, table.span(), &names);
                    if names.len() != cols.len() {
                        let message = format!(
                            "{} column(s) reference {} column(s); the counts must match",
                            cols.len(),
                            names.len()
                        );
                        self.error(list.span(), message);
                    }
                    acc = Some(FkAcc {
                        target,
                        referenced: names.into_iter().map(|n| n.text).collect(),
                        ..FkAcc::default()
                    });
                }
                ("references", Some(_)) => self.error(m.name.span, "`references` appears twice"),
                ("name", Some(a)) => {
                    if let Some([s]) = self.call(m, 1, 1) {
                        a.name = self.string(s);
                    }
                }
                (_, Some(a)) if FK_METHODS.contains(&method) => self.fk_method(a, m),
                (_, Some(_)) => {
                    let message = format!(
                        "unknown foreign key method `{method}`; expected name, on_delete, on_update, deferrable or initially_deferred"
                    );
                    self.error(m.name.span, message);
                }
                (_, None) => self.error(m.name.span, "start with `.references(table, [columns])`"),
            }
        }
        match acc {
            Some(acc) => t.fks.push(Self::finish_fk(&acc, &cols)),
            None if methods.is_empty() => self.error(
                head.name.span,
                "a foreign key needs `.references(table, [columns])`",
            ),
            None => {}
        }
    }

    fn index(&mut self, t: &mut TableOut, columns: &[String], head: &Seg, methods: &[Seg]) {
        let Some([name, list]) = self.call(head, 2, 2) else {
            return;
        };
        let (Some(name), Some(items)) = (self.string(name), self.list(list)) else {
            return;
        };
        if items.is_empty() {
            self.error(
                list.span(),
                "an index needs at least one column or expression",
            );
        }
        let (index_ty, method_ty) = (path("Index"), path("IndexMethod"));
        let cols: Vec<TokenStream> = items
            .iter()
            .filter_map(|i| self.index_column(columns, i))
            .collect();
        let mut tokens = quote! { #index_ty::new(#name, [#(#cols),*]) };
        for m in methods {
            match m.name.text.as_str() {
                "unique" => {
                    if self.call(m, 0, 0).is_some() {
                        tokens = quote! { #tokens.unique() };
                    }
                }
                "using" => {
                    if let Some([a]) = self.call(m, 1, 1)
                        && let Some(n) = self.name(a)
                    {
                        let n = n.text;
                        tokens = quote! { #tokens.method(#method_ty::from_name(#n)) };
                    }
                }
                "where_sql" => {
                    if let Some([a]) = self.call(m, 1, 1)
                        && let Some(sql) = self.string(a)
                    {
                        tokens = quote! { #tokens.where_clause(#sql) };
                    }
                }
                "include" => {
                    if let Some([a]) = self.call(m, 1, 1)
                        && let Some(cols) = self.column_names(a, Some(columns), "this table")
                    {
                        tokens = quote! { #tokens.include([#(#cols),*]) };
                    }
                }
                other => {
                    let message = format!(
                        "unknown index method `{other}`; expected unique, using, where_sql or include"
                    );
                    self.error(m.name.span, message);
                }
            }
        }
        t.indexes.push(tokens);
    }

    /// `col`, `col.desc().nulls_first()`, `sql("lower(email)")`, `"col"`.
    fn index_column(&mut self, columns: &[String], arg: &Arg) -> Option<TokenStream> {
        let ty = path("IndexColumn");
        let (mut tokens, methods) = match arg {
            Arg::Str(_) => {
                let name = self.name(arg)?;
                (self.index_plain(columns, &name), &[][..])
            }
            Arg::Chain(chain) => {
                let head = chain.segs.first()?;
                let methods = chain.segs.get(1..).unwrap_or_default();
                if head.args.is_some() {
                    if head.name.text != "sql" {
                        self.error(
                            head.name.span,
                            "expected a column name or `sql(\"expression\")`",
                        );
                        return None;
                    }
                    let [expr] = self.call(head, 1, 1)? else {
                        return None;
                    };
                    let sql = self.string(expr)?;
                    (quote! { #ty::expression(#sql) }, methods)
                } else {
                    (self.index_plain(columns, &head.name), methods)
                }
            }
            _ => {
                self.error(
                    arg.span(),
                    format!(
                        "expected a column name or `sql(\"expression\")`, found {}",
                        arg.describe()
                    ),
                );
                return None;
            }
        };
        let nulls = path("NullsOrder");
        for m in methods {
            match m.name.text.as_str() {
                "asc" => {
                    self.call(m, 0, 0);
                }
                "desc" => {
                    if self.call(m, 0, 0).is_some() {
                        tokens = quote! { #tokens.desc() };
                    }
                }
                "nulls_first" | "nulls_last" => {
                    if self.call(m, 0, 0).is_some() {
                        let v: TokenStream = if m.name.text == "nulls_first" {
                            "First"
                        } else {
                            "Last"
                        }
                        .parse()
                        .ok()?;
                        tokens = quote! { #tokens.nulls(#nulls::#v) };
                    }
                }
                "opclass" => {
                    if let Some([a]) = self.call(m, 1, 1)
                        && let Some(oc) = self.string(a)
                    {
                        tokens = quote! { #tokens.opclass(#oc) };
                    }
                }
                other => {
                    let message = format!(
                        "unknown index column method `{other}`; expected asc, desc, nulls_first, nulls_last or opclass"
                    );
                    self.error(m.name.span, message);
                }
            }
        }
        Some(tokens)
    }

    fn index_plain(&mut self, columns: &[String], name: &Name) -> TokenStream {
        if !columns.contains(&name.text) {
            let message = format!(
                "unknown column `{}` in this table; it has: {}",
                name.text,
                columns.join(", ")
            );
            self.error(name.span, message);
        }
        let ty = path("IndexColumn");
        let n = &name.text;
        quote! { #ty::column(#n) }
    }
}

const FK_METHODS: &[&str] = &["on_delete", "on_update", "deferrable", "initially_deferred"];
const EXCLUSIVE: &[&str] = &[
    "default",
    "default_sql",
    "generated_always_as",
    "identity_always",
    "identity_by_default",
];
const COLUMN_METHODS: &str = "not_null, array, default, default_sql, generated_always_as, identity_always, identity_by_default, primary_key, unique, references, on_delete, on_update, deferrable, initially_deferred, fk_name, renamed_from";

#[derive(Default)]
struct Attrs {
    renamed_from: Option<String>,
    rls: bool,
}

struct ColOut {
    name: String,
    expr: TokenStream,
}

#[derive(Default)]
struct TableOut {
    columns: Vec<ColOut>,
    primary_keys: Vec<(TokenStream, Span, Vec<String>)>,
    uniques: Vec<TokenStream>,
    fks: Vec<TokenStream>,
    indexes: Vec<TokenStream>,
    checks: Vec<TokenStream>,
}

/// A foreign key being assembled from `references(..)` and its modifiers.
#[derive(Default)]
struct FkAcc {
    target: Key,
    referenced: Vec<String>,
    name: Option<String>,
    on_delete: Option<TokenStream>,
    on_update: Option<TokenStream>,
    deferral: Option<&'static str>,
}
