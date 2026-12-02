//! Syntax of the schema DSL. No semantics here: this only turns tokens into a small tree that keeps every span.

use proc_macro2::Span;
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream};
use syn::{
    Attribute, Ident, LitBool, LitFloat, LitInt, LitStr, Token, braced, bracketed, parenthesized,
};

/// An identifier (raw `r#` prefix removed, keywords allowed) or a string literal, with its span.
#[derive(Clone)]
pub struct Name {
    pub text: String,
    pub span: Span,
}

impl Parse for Name {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        if input.peek(LitStr) {
            let lit: LitStr = input.parse()?;
            return Ok(Self {
                text: lit.value(),
                span: lit.span(),
            });
        }
        let ident = Ident::parse_any(input)?;
        Ok(Self {
            text: ident.unraw().to_string(),
            span: ident.span(),
        })
    }
}

/// `schema.name` or `name`.
#[derive(Clone)]
pub struct QName {
    pub schema: Option<Name>,
    pub name: Name,
}

impl Parse for QName {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let first: Name = input.parse()?;
        if input.peek(Token![.]) {
            input.parse::<Token![.]>()?;
            return Ok(Self {
                schema: Some(first),
                name: input.parse()?,
            });
        }
        Ok(Self {
            schema: None,
            name: first,
        })
    }
}

/// An argument inside parentheses or brackets.
#[derive(Clone)]
pub enum Arg {
    Str(LitStr),
    Int(i64, Span),
    Float(String, Span),
    Bool(bool, Span),
    List(Vec<Arg>, Span),
    Chain(Chain),
}

impl Arg {
    pub fn span(&self) -> Span {
        match self {
            Self::Str(l) => l.span(),
            Self::Int(_, s) | Self::Float(_, s) | Self::Bool(_, s) | Self::List(_, s) => *s,
            Self::Chain(c) => c.span(),
        }
    }

    /// What the argument looks like, for error messages.
    pub fn describe(&self) -> &'static str {
        match self {
            Self::Str(_) => "a string",
            Self::Int(..) => "an integer",
            Self::Float(..) => "a number",
            Self::Bool(..) => "a boolean",
            Self::List(..) => "a list",
            Self::Chain(_) => "a name",
        }
    }
}

impl Parse for Arg {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        // `"a b".desc()` and `"my schema"."t"` are names with a tail: a chain, not a string.
        if input.peek(LitStr) && !input.peek2(Token![.]) {
            return Ok(Self::Str(input.parse()?));
        }
        if input.peek(LitBool) {
            let b: LitBool = input.parse()?;
            return Ok(Self::Bool(b.value, b.span()));
        }
        if input.peek(Token![-]) || input.peek(LitInt) || input.peek(LitFloat) {
            let minus = input.parse::<Option<Token![-]>>()?;
            let sign = if minus.is_some() { "-" } else { "" };
            if input.peek(LitInt) {
                let n: LitInt = input.parse()?;
                let value: i64 = format!("{sign}{}", n.base10_digits())
                    .parse()
                    .map_err(|_| {
                        syn::Error::new(n.span(), "integer out of range for a 64-bit value")
                    })?;
                return Ok(Self::Int(value, n.span()));
            }
            let f: LitFloat = input.parse()?;
            return Ok(Self::Float(
                format!("{sign}{}", f.base10_digits()),
                f.span(),
            ));
        }
        if input.peek(syn::token::Bracket) {
            let content;
            let bracket = bracketed!(content in input);
            let items = content.parse_terminated(Arg::parse, Token![,])?;
            return Ok(Self::List(items.into_iter().collect(), bracket.span.join()));
        }
        Ok(Self::Chain(input.parse()?))
    }
}

/// One `name` or `name(args)` in a chain.
#[derive(Clone)]
pub struct Seg {
    pub name: Name,
    /// `Some` when parentheses followed the name.
    pub args: Option<(Vec<Arg>, Span)>,
}

impl Seg {
    pub fn args(&self) -> &[Arg] {
        self.args.as_ref().map_or(&[], |(a, _)| a.as_slice())
    }
}

/// `a.b(1).c`: dotted names with optional calls. Used for column definitions, qualified names and method chains.
#[derive(Clone)]
pub struct Chain {
    pub segs: Vec<Seg>,
}

impl Chain {
    pub fn span(&self) -> Span {
        self.segs
            .first()
            .map_or_else(Span::call_site, |s| s.name.span)
    }

    /// The dotted text, when no segment has arguments (`organizations.id`).
    pub fn plain_path(&self) -> Option<Vec<&Name>> {
        self.segs
            .iter()
            .map(|s| s.args.is_none().then_some(&s.name))
            .collect()
    }
}

impl Parse for Chain {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut segs = Vec::new();
        loop {
            // A string names what an identifier cannot (`"my schema"."Odd Type"()`).
            let name = Name::parse(input)?;
            let args = if input.peek(syn::token::Paren) {
                let content;
                let paren = parenthesized!(content in input);
                let list = content.parse_terminated(Arg::parse, Token![,])?;
                Some((list.into_iter().collect(), paren.span.join()))
            } else {
                None
            };
            segs.push(Seg { name, args });
            if input.peek(Token![.]) {
                input.parse::<Token![.]>()?;
            } else {
                return Ok(Self { segs });
            }
        }
    }
}

impl Name {
    fn parse_ident(input: ParseStream) -> syn::Result<Self> {
        let ident = Ident::parse_any(input)?;
        Ok(Self {
            text: ident.unraw().to_string(),
            span: ident.span(),
        })
    }
}

/// `key = value` or a bare `key` flag.
pub struct Opt {
    pub key: Name,
    pub value: Option<Arg>,
}

impl Parse for Opt {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let key = Name::parse_ident(input)?;
        let value = if input.peek(Token![=]) {
            input.parse::<Token![=]>()?;
            Some(input.parse()?)
        } else {
            None
        };
        Ok(Self { key, value })
    }
}

fn parse_opts(input: ParseStream) -> syn::Result<Vec<Opt>> {
    let content;
    braced!(content in input);
    Ok(content
        .parse_terminated(Opt::parse, Token![,])?
        .into_iter()
        .collect())
}

#[derive(Clone)]
pub enum TableItem {
    Column {
        name: Name,
        chain: Chain,
    },
    Constraint(Chain),
    /// `..fragment`
    Include(Name),
}

pub struct Table {
    pub attrs: Vec<Attribute>,
    pub name: QName,
    pub items: Vec<TableItem>,
}

pub enum Item {
    Schema(Name),
    TypeAlias {
        name: Name,
        sql: LitStr,
    },
    Enum {
        attrs: Vec<Attribute>,
        name: QName,
        values: Vec<LitStr>,
    },
    Sequence {
        name: QName,
        opts: Vec<Opt>,
    },
    Fragment {
        name: Name,
        items: Vec<TableItem>,
    },
    Table(Table),
    Raw {
        name: QName,
        opts: Vec<Opt>,
    },
}

/// The whole macro input.
pub struct Input {
    pub items: Vec<Item>,
}

impl Parse for Input {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut items = Vec::new();
        while !input.is_empty() {
            items.push(input.parse()?);
        }
        Ok(Self { items })
    }
}

impl Parse for Item {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let attrs = input.call(Attribute::parse_outer)?;
        if input.peek(Token![type]) {
            input.parse::<Token![type]>()?;
            let name = Name::parse_ident(input)?;
            input.parse::<Token![=]>()?;
            let sql = input.parse()?;
            input.parse::<Token![;]>()?;
            return Ok(Self::TypeAlias { name, sql });
        }
        if input.peek(Token![enum]) {
            input.parse::<Token![enum]>()?;
            let name = input.parse()?;
            let content;
            braced!(content in input);
            let values = content.parse_terminated(<LitStr as Parse>::parse, Token![,])?;
            return Ok(Self::Enum {
                attrs,
                name,
                values: values.into_iter().collect(),
            });
        }
        let keyword = Ident::parse_any(input)?;
        match keyword.to_string().as_str() {
            "schema" => {
                let name = Name::parse(input)?;
                input.parse::<Token![;]>()?;
                Ok(Self::Schema(name))
            }
            "sequence" => {
                let name = input.parse()?;
                Ok(Self::Sequence {
                    name,
                    opts: parse_opts(input)?,
                })
            }
            "raw" => {
                let name = input.parse()?;
                Ok(Self::Raw {
                    name,
                    opts: parse_opts(input)?,
                })
            }
            "columns" => {
                let name = Name::parse_ident(input)?;
                Ok(Self::Fragment {
                    name,
                    items: parse_table_items(input)?,
                })
            }
            "table" => {
                let name = input.parse()?;
                Ok(Self::Table(Table {
                    attrs,
                    name,
                    items: parse_table_items(input)?,
                }))
            }
            _ => Err(syn::Error::new(
                keyword.span(),
                "expected `schema`, `type`, `enum`, `sequence`, `columns`, `table` or `raw`",
            )),
        }
    }
}

fn parse_table_items(input: ParseStream) -> syn::Result<Vec<TableItem>> {
    let content;
    braced!(content in input);
    let mut items = Vec::new();
    while !content.is_empty() {
        items.push(parse_table_item(&content)?);
        if !content.is_empty() {
            content.parse::<Token![,]>()?;
        }
    }
    Ok(items)
}

fn parse_table_item(input: ParseStream) -> syn::Result<TableItem> {
    if input.peek(Token![..]) {
        input.parse::<Token![..]>()?;
        return Ok(TableItem::Include(Name::parse_ident(input)?));
    }
    // `name: type()...` is a column; `primary_key([..])...` is a table-level entry.
    if (input.peek(Ident::peek_any) || input.peek(LitStr)) && input.peek2(Token![:]) {
        let name: Name = input.parse()?;
        input.parse::<Token![:]>()?;
        return Ok(TableItem::Column {
            name,
            chain: input.parse()?,
        });
    }
    Ok(TableItem::Constraint(input.parse()?))
}
