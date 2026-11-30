//! PostgreSQL's rules for identifiers: generated names, quoting, and the type spelling that depends on both.
//!
//! Minimum supported PostgreSQL: 15. Where a rule changed in a later release the stricter spelling is used.

/// Longest identifier PostgreSQL keeps (`NAMEDATALEN - 1`), in bytes.
pub(crate) const MAX_IDENTIFIER_BYTES: usize = 63;

/// The longest prefix of `s` that is at most `max` bytes and ends on a character boundary (`pg_mbcliplen` in UTF-8).
fn clip(s: &str, max: usize) -> &str {
    let mut end = max.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// `makeObjectName`: `name1_name2_label`, shortening the longer of the two names until it fits in 63 bytes.
fn make_object_name(name1: &str, name2: Option<&str>, label: &str) -> String {
    let overhead = label.len() + 1 + usize::from(name2.is_some());
    let available = MAX_IDENTIFIER_BYTES.saturating_sub(overhead);
    let (mut n1, mut n2) = (name1.len(), name2.map_or(0, str::len));
    while n1 + n2 > available {
        if n1 > n2 {
            n1 -= 1;
        } else {
            n2 -= 1;
        }
    }
    let mut out = clip(name1, n1).to_owned();
    if let Some(name2) = name2 {
        out.push('_');
        out.push_str(clip(name2, n2));
    }
    out.push('_');
    out.push_str(label);
    out
}

/// `ChooseIndexNameAddition` / `ChooseForeignKeyConstraintNameAddition`: the column names joined with `_`, stopping
/// once 64 bytes are reached. `None` when there are no columns.
fn columns_addition(columns: &[String]) -> Option<String> {
    if columns.is_empty() {
        return None;
    }
    let mut out = String::new();
    for c in columns {
        if !out.is_empty() {
            out.push('_');
        }
        out.push_str(clip(c, MAX_IDENTIFIER_BYTES));
        if out.len() > MAX_IDENTIFIER_BYTES {
            break;
        }
    }
    Some(out)
}

/// `ChooseRelationName` / `ChooseConstraintName`: the default name of a key, with a numeric suffix on the label
/// (`key1`, `key2`...) while `taken` says the name is in use.
pub(crate) fn choose_name(
    table: &str,
    columns: &[String],
    label: &str,
    taken: impl Fn(&str) -> bool,
) -> String {
    let addition = columns_addition(columns);
    let mut name = make_object_name(table, addition.as_deref(), label);
    let mut pass = 0;
    while taken(&name) {
        pass += 1;
        name = make_object_name(table, addition.as_deref(), &format!("{label}{pass}"));
    }
    name
}

/// `choose_name` for a primary key, whose name has no column part.
pub(crate) fn choose_pkey_name(table: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut name = make_object_name(table, None, "pkey");
    let mut pass = 0;
    while taken(&name) {
        pass += 1;
        name = make_object_name(table, None, &format!("pkey{pass}"));
    }
    name
}

/// Keywords that PostgreSQL's `quote_identifier` quotes (every category except `UNRESERVED_KEYWORD`), in PostgreSQL
/// 15 to 17, sorted for binary search.
const QUOTED_KEYWORDS: &[&str] = &[
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "authorization",
    "between",
    "bigint",
    "binary",
    "bit",
    "boolean",
    "both",
    "case",
    "cast",
    "char",
    "character",
    "check",
    "coalesce",
    "collate",
    "collation",
    "column",
    "concurrently",
    "constraint",
    "create",
    "cross",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "dec",
    "decimal",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "exists",
    "extract",
    "false",
    "fetch",
    "float",
    "for",
    "foreign",
    "freeze",
    "from",
    "full",
    "grant",
    "greatest",
    "group",
    "grouping",
    "having",
    "ilike",
    "in",
    "initially",
    "inner",
    "inout",
    "int",
    "integer",
    "intersect",
    "interval",
    "into",
    "is",
    "isnull",
    "join",
    "json",
    "json_array",
    "json_arrayagg",
    "json_object",
    "json_objectagg",
    "json_scalar",
    "json_serialize",
    "json_table",
    "lateral",
    "leading",
    "least",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "merge_action",
    "national",
    "natural",
    "nchar",
    "none",
    "normalize",
    "not",
    "notnull",
    "null",
    "nullif",
    "numeric",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "out",
    "outer",
    "overlaps",
    "overlay",
    "placing",
    "position",
    "precision",
    "primary",
    "real",
    "references",
    "returning",
    "right",
    "row",
    "select",
    "session_user",
    "setof",
    "similar",
    "smallint",
    "some",
    "substring",
    "symmetric",
    "system_user",
    "table",
    "tablesample",
    "then",
    "time",
    "timestamp",
    "to",
    "trailing",
    "treat",
    "trim",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "values",
    "varchar",
    "variadic",
    "verbose",
    "when",
    "where",
    "window",
    "with",
    "xmlattributes",
    "xmlconcat",
    "xmlelement",
    "xmlexists",
    "xmlforest",
    "xmlnamespaces",
    "xmlparse",
    "xmlpi",
    "xmlroot",
    "xmlserialize",
    "xmltable",
];

/// Whether PostgreSQL's `quote_identifier` would put `ident` in double quotes.
pub(crate) fn needs_quotes(ident: &str) -> bool {
    let mut chars = ident.chars();
    let safe_start = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_');
    !(safe_start
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && QUOTED_KEYWORDS.binary_search(&ident).is_err())
}

/// `quote_identifier`: the identifier as PostgreSQL prints it (quoted only when needed).
pub(crate) fn quote_identifier(ident: &str) -> String {
    if needs_quotes(ident) {
        format!("\"{}\"", ident.replace('"', "\"\""))
    } else {
        ident.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyword_list_is_sorted() {
        assert!(QUOTED_KEYWORDS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn quoting_follows_postgres() {
        assert!(!needs_quotes("status"));
        assert!(needs_quotes("Order"));
        assert!(needs_quotes("order"));
        assert!(needs_quotes("a b"));
        assert!(needs_quotes("1a"));
        assert!(!needs_quotes("_a1"));
        assert!(!needs_quotes("name"));
    }

    #[test]
    fn suffix_on_collision() {
        let taken = |n: &str| n == "t_a_key" || n == "t_a_key1";
        assert_eq!(choose_name("t", &["a".into()], "key", taken), "t_a_key2");
    }
}
