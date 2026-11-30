//! Renders [`Change`]s as PostgreSQL statements. Every identifier is quoted; types print in their canonical spelling.

use std::fmt::Write as _;

use super::Change;
use crate::model::{
    Check, Column, DefaultValue, Deferral, ForeignKey, IdentityKind, Index, IndexColumn, IndexKey,
    IndexMethod, Literal, NullsOrder, ObjectName, PrimaryKey, ReferentialAction, Sequence,
    SortOrder, SqlType, Table, Unique,
};

/// An identifier, always quoted.
pub(super) fn q(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// A qualified name, always quoted.
pub(super) fn qn(name: &ObjectName) -> String {
    format!("{}.{}", q(&name.schema), q(&name.name))
}

fn text_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn column_list(columns: &[String]) -> String {
    columns.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ")
}

fn literal(l: &Literal) -> String {
    match l {
        Literal::Bool(b) => b.to_string(),
        Literal::Int(i) => i.to_string(),
        Literal::Number(n)
            if !n.is_empty()
                && n.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '-' | '+' | '.'))
                && n.chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E')) =>
        {
            n.clone()
        }
        Literal::Number(n) => text_literal(n),
        Literal::Text(t) => text_literal(t),
    }
}

/// Wraps an expression in parentheses when it has a space outside quotes and brackets (so `DEFAULT now() + x` is valid).
fn default_expr(sql: &str) -> String {
    let (mut depth, mut quote) = (0_i32, None::<char>);
    for c in sql.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '\'' | '"') => quote = Some(c),
            (None, '(' | '[') => depth += 1,
            (None, ')' | ']') => depth -= 1,
            (None, c) if c.is_whitespace() && depth == 0 => return format!("({sql})"),
            _ => {}
        }
    }
    sql.to_owned()
}

fn default_sql(d: &DefaultValue) -> String {
    match d {
        DefaultValue::Literal(l) => literal(l),
        DefaultValue::Sql(s) => default_expr(s),
    }
}

fn identity_sql(kind: IdentityKind) -> &'static str {
    match kind {
        IdentityKind::Always => "ALWAYS",
        IdentityKind::ByDefault => "BY DEFAULT",
    }
}

/// A type for generated SQL: enums are always schema-qualified (`"public"."mood"`), so a migration does not depend on
/// the runner's `search_path`. Everything else keeps the canonical spelling.
fn type_sql(t: &SqlType) -> String {
    match t {
        SqlType::Enum(n) => qn(n),
        SqlType::Array(inner) => format!("{}[]", type_sql(element(inner))),
        other => other.to_string(),
    }
}

fn column_def(c: &Column) -> String {
    let mut s = format!("{} {}", q(&c.name), type_sql(&c.ty));
    if let Some(g) = &c.generated {
        let _ = write!(s, " GENERATED ALWAYS AS ({g}) STORED");
    }
    if let Some(i) = c.identity {
        let _ = write!(s, " GENERATED {} AS IDENTITY", identity_sql(i));
    }
    if let Some(d) = &c.default {
        let _ = write!(s, " DEFAULT {}", default_sql(d));
    }
    if c.not_null && c.identity.is_none() {
        s.push_str(" NOT NULL");
    }
    s
}

fn action(a: ReferentialAction) -> &'static str {
    match a {
        ReferentialAction::NoAction => "NO ACTION",
        ReferentialAction::Restrict => "RESTRICT",
        ReferentialAction::Cascade => "CASCADE",
        ReferentialAction::SetNull => "SET NULL",
        ReferentialAction::SetDefault => "SET DEFAULT",
    }
}

fn pk_def(k: &PrimaryKey) -> String {
    format!(
        "CONSTRAINT {} PRIMARY KEY ({})",
        q(&k.name),
        column_list(&k.columns)
    )
}

fn unique_def(u: &Unique) -> String {
    let nulls = if u.nulls_not_distinct {
        " NULLS NOT DISTINCT"
    } else {
        ""
    };
    format!(
        "CONSTRAINT {} UNIQUE{nulls} ({})",
        q(&u.name),
        column_list(&u.columns)
    )
}

fn check_def(c: &Check) -> String {
    format!("CONSTRAINT {} CHECK ({})", q(&c.name), c.expression)
}

fn fk_def(f: &ForeignKey) -> String {
    let mut s = format!(
        "CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
        q(&f.name),
        column_list(&f.columns),
        qn(&f.references),
        column_list(&f.referenced_columns)
    );
    if f.on_delete != ReferentialAction::NoAction {
        let _ = write!(s, " ON DELETE {}", action(f.on_delete));
    }
    if f.on_update != ReferentialAction::NoAction {
        let _ = write!(s, " ON UPDATE {}", action(f.on_update));
    }
    match f.deferral {
        Some(Deferral::InitiallyImmediate) => s.push_str(" DEFERRABLE INITIALLY IMMEDIATE"),
        Some(Deferral::InitiallyDeferred) => s.push_str(" DEFERRABLE INITIALLY DEFERRED"),
        None => {}
    }
    s
}

fn index_column(c: &IndexColumn) -> String {
    let mut s = match &c.key {
        IndexKey::Column(n) => q(n),
        IndexKey::Expression(e) => format!("({e})"),
    };
    if let Some(o) = &c.opclass {
        let _ = write!(s, " {o}");
    }
    if c.order == SortOrder::Desc {
        s.push_str(" DESC");
    }
    match c.nulls {
        Some(NullsOrder::First) => s.push_str(" NULLS FIRST"),
        Some(NullsOrder::Last) => s.push_str(" NULLS LAST"),
        None => {}
    }
    s
}

fn method(m: &IndexMethod) -> String {
    match m {
        IndexMethod::Btree => "btree".to_owned(),
        IndexMethod::Hash => "hash".to_owned(),
        IndexMethod::Gist => "gist".to_owned(),
        IndexMethod::SpGist => "spgist".to_owned(),
        IndexMethod::Gin => "gin".to_owned(),
        IndexMethod::Brin => "brin".to_owned(),
        IndexMethod::Other(o) => q(o),
    }
}

fn create_index(table: &ObjectName, i: &Index) -> String {
    let mut s = format!(
        "CREATE {}INDEX {} ON {} USING {} ({})",
        if i.unique { "UNIQUE " } else { "" },
        q(&i.name),
        qn(table),
        method(&i.method),
        i.columns
            .iter()
            .map(index_column)
            .collect::<Vec<_>>()
            .join(", ")
    );
    if !i.include.is_empty() {
        let _ = write!(s, " INCLUDE ({})", column_list(&i.include));
    }
    if let Some(w) = &i.where_clause {
        let _ = write!(s, " WHERE ({w})");
    }
    s
}

/// The unique constraints PostgreSQL keeps: in `CREATE TABLE` a unique constraint on the same columns as the primary
/// key or as an earlier unique constraint (same `NULLS NOT DISTINCT`) is dropped silently, while `ADD CONSTRAINT` keeps
/// it. `CREATE TABLE` uses this list; the diff adds the others with `ADD CONSTRAINT`, so a fresh table and a migrated
/// one agree (both keep every constraint).
pub(super) fn effective_uniques(t: &Table) -> Vec<&Unique> {
    let mut kept: Vec<&Unique> = Vec::new();
    for u in &t.uniques {
        let same_as_pk = !u.nulls_not_distinct
            && t.primary_key
                .as_ref()
                .is_some_and(|k| k.columns == u.columns);
        let same_as_unique = kept
            .iter()
            .any(|k| k.columns == u.columns && k.nulls_not_distinct == u.nulls_not_distinct);
        if !same_as_pk && !same_as_unique {
            kept.push(u);
        }
    }
    kept
}

fn create_table(t: &Table) -> String {
    let mut items: Vec<String> = t.columns.iter().map(column_def).collect();
    items.extend(t.primary_key.iter().map(pk_def));
    items.extend(effective_uniques(t).into_iter().map(unique_def));
    items.extend(t.checks.iter().map(check_def));
    if items.is_empty() {
        return format!("CREATE TABLE {} ()", qn(&t.name));
    }
    format!(
        "CREATE TABLE {} (\n  {}\n)",
        qn(&t.name),
        items.join(",\n  ")
    )
}

fn create_enum(name: &ObjectName, labels: &[String]) -> String {
    let labels = labels
        .iter()
        .map(|l| text_literal(l))
        .collect::<Vec<_>>()
        .join(", ");
    format!("CREATE TYPE {} AS ENUM ({labels})", qn(name))
}

/// The name an enum gets while it is being recreated (`<name>__dk_old`, clipped to 63 bytes).
pub(super) fn recreate_old_name(name: &ObjectName) -> ObjectName {
    const SUFFIX: &str = "__dk_old";
    let mut base = name.name.clone();
    while base.len() + SUFFIX.len() > 63 {
        base.pop();
    }
    ObjectName::new(name.schema.clone(), format!("{base}{SUFFIX}"))
}

fn sequence_options(s: &Sequence, alter: bool) -> Vec<String> {
    let mut o = Vec::new();
    let increment = s.increment.unwrap_or(1);
    if alter || s.increment.is_some() {
        o.push(format!("INCREMENT BY {increment}"));
    }
    match (s.min_value, alter) {
        (Some(v), _) => o.push(format!("MINVALUE {v}")),
        (None, true) => o.push("NO MINVALUE".to_owned()),
        (None, false) => {}
    }
    match (s.max_value, alter) {
        (Some(v), _) => o.push(format!("MAXVALUE {v}")),
        (None, true) => o.push("NO MAXVALUE".to_owned()),
        (None, false) => {}
    }
    let start = if increment < 0 {
        s.max_value.unwrap_or(-1)
    } else {
        s.min_value.unwrap_or(1)
    };
    match (s.start, alter) {
        (Some(v), _) => o.push(format!("START WITH {v}")),
        (None, true) => o.push(format!("START WITH {start}")),
        (None, false) => {}
    }
    match (s.cache, alter) {
        (Some(v), _) => o.push(format!("CACHE {v}")),
        (None, true) => o.push("CACHE 1".to_owned()),
        (None, false) => {}
    }
    if s.cycle {
        o.push("CYCLE".to_owned());
    } else if alter {
        o.push("NO CYCLE".to_owned());
    }
    o
}

/// `true` when changing a column from `old` to `new` has an assignment cast, so `USING` is not needed.
pub(super) fn using_needed(old: &SqlType, new: &SqlType) -> bool {
    fn family(t: &SqlType) -> Option<u8> {
        match t {
            SqlType::SmallInt
            | SqlType::Integer
            | SqlType::BigInt
            | SqlType::Numeric { .. }
            | SqlType::Real
            | SqlType::DoublePrecision => Some(0),
            SqlType::Text | SqlType::Varchar(_) | SqlType::Char(_) => Some(1),
            SqlType::Date | SqlType::Timestamp { .. } => Some(2),
            SqlType::Time { .. } => Some(3),
            SqlType::Interval { .. } => Some(4),
            _ => None,
        }
    }
    match (old, new) {
        (SqlType::Array(a), SqlType::Array(b)) => using_needed(a, b),
        (SqlType::Array(_), _) | (_, SqlType::Array(_)) => true,
        (a, b) => family(a).is_none() || family(a) != family(b),
    }
}

fn element(t: &SqlType) -> &SqlType {
    match t {
        SqlType::Array(inner) => element(inner),
        other => other,
    }
}

fn using_expr(column: &str, old: &SqlType, new: &SqlType) -> String {
    let enums =
        matches!(element(old), SqlType::Enum(_)) || matches!(element(new), SqlType::Enum(_));
    if enums {
        let bridge = if matches!(new, SqlType::Array(_)) {
            "text[]"
        } else {
            "text"
        };
        format!("{}::{bridge}::{}", q(column), type_sql(new))
    } else {
        format!("{}::{}", q(column), type_sql(new))
    }
}

fn alter_table(table: &ObjectName, action: &str) -> String {
    format!("ALTER TABLE {} {action}", qn(table))
}

fn alter_column(table: &ObjectName, column: &str, action: &str) -> String {
    alter_table(table, &format!("ALTER COLUMN {} {action}", q(column)))
}

impl Change {
    /// The statements of this change, without the closing `;`.
    #[must_use]
    #[allow(clippy::too_many_lines, reason = "one arm per change kind")]
    pub(super) fn statements(&self) -> Vec<String> {
        match self {
            Self::CreateSchema(s) => vec![format!("CREATE SCHEMA {}", q(s))],
            Self::DropSchema(s) => vec![format!("DROP SCHEMA {}", q(s))],
            Self::CreateEnum(e) => vec![create_enum(&e.name, &e.values)],
            Self::AddEnumValue {
                name,
                value,
                before,
                after,
            } => {
                let position = match (before, after) {
                    (Some(b), _) => format!(" BEFORE {}", text_literal(b)),
                    (None, Some(a)) => format!(" AFTER {}", text_literal(a)),
                    (None, None) => String::new(),
                };
                vec![format!(
                    "ALTER TYPE {} ADD VALUE {}{position}",
                    qn(name),
                    text_literal(value)
                )]
            }
            Self::RecreateEnum(e) => vec![
                format!(
                    "ALTER TYPE {} RENAME TO {}",
                    qn(&e.name),
                    q(&recreate_old_name(&e.name).name)
                ),
                create_enum(&e.name, &e.values),
            ],
            Self::DropEnum(n) => vec![format!("DROP TYPE {}", qn(n))],
            Self::RenameEnum { from, to } => rename_with_schema("TYPE", from, to),
            Self::CreateSequence(s) => {
                let mut sql = format!("CREATE SEQUENCE {}", qn(&s.name));
                for o in sequence_options(s, false) {
                    let _ = write!(sql, " {o}");
                }
                vec![sql]
            }
            Self::AlterSequence(s) => {
                // PostgreSQL checks the current value against new bounds. A sequence nobody has called is restarted at
                // its (new) start, like a fresh one; one in use keeps its value (and fails loudly if it is out of range).
                let alter = format!(
                    "ALTER SEQUENCE {} {}",
                    qn(&s.name),
                    sequence_options(s, true).join(" ")
                );
                vec![format!(
                    "DO $dk$ BEGIN IF (SELECT is_called FROM {}) THEN {alter}; ELSE {alter} RESTART; END IF; END $dk$",
                    qn(&s.name)
                )]
            }
            Self::RenameSequence { from, to } => rename_with_schema("SEQUENCE", from, to),
            Self::DropSequence(n) => vec![format!("DROP SEQUENCE {}", qn(n))],
            Self::CreateTable(t) => vec![create_table(t)],
            Self::DropTable(n) => vec![format!("DROP TABLE {}", qn(n))],
            Self::RenameTable { from, to } => rename_with_schema("TABLE", from, to),
            Self::SetRowLevelSecurity { table, enabled } => {
                let verb = if *enabled { "ENABLE" } else { "DISABLE" };
                vec![alter_table(table, &format!("{verb} ROW LEVEL SECURITY"))]
            }
            Self::AddColumn { table, column } => {
                vec![alter_table(
                    table,
                    &format!("ADD COLUMN {}", column_def(column)),
                )]
            }
            Self::DropColumn { table, column } => {
                vec![alter_table(table, &format!("DROP COLUMN {}", q(column)))]
            }
            Self::RenameColumn { table, from, to } => {
                vec![alter_table(
                    table,
                    &format!("RENAME COLUMN {} TO {}", q(from), q(to)),
                )]
            }
            Self::AlterColumnType {
                table,
                column,
                from,
                to,
                using,
            } => {
                let using = if *using {
                    format!(" USING {}", using_expr(column, from, to))
                } else {
                    String::new()
                };
                vec![alter_column(
                    table,
                    column,
                    &format!("SET DATA TYPE {}{using}", type_sql(to)),
                )]
            }
            Self::SetNotNull { table, column } => vec![alter_column(table, column, "SET NOT NULL")],
            Self::DropNotNull { table, column } => {
                vec![alter_column(table, column, "DROP NOT NULL")]
            }
            Self::SetDefault {
                table,
                column,
                default,
            } => {
                vec![alter_column(
                    table,
                    column,
                    &format!("SET DEFAULT {}", default_sql(default)),
                )]
            }
            Self::DropDefault { table, column } => {
                vec![alter_column(table, column, "DROP DEFAULT")]
            }
            Self::AddIdentity {
                table,
                column,
                kind,
            } => {
                vec![alter_column(
                    table,
                    column,
                    &format!("ADD GENERATED {} AS IDENTITY", identity_sql(*kind)),
                )]
            }
            Self::SetIdentity {
                table,
                column,
                kind,
            } => {
                vec![alter_column(
                    table,
                    column,
                    &format!("SET GENERATED {}", identity_sql(*kind)),
                )]
            }
            Self::DropIdentity { table, column } => {
                vec![alter_column(table, column, "DROP IDENTITY")]
            }
            Self::DropExpression { table, column } => {
                vec![alter_column(table, column, "DROP EXPRESSION")]
            }
            Self::AddPrimaryKey { table, key } => {
                vec![alter_table(table, &format!("ADD {}", pk_def(key)))]
            }
            Self::AddUnique { table, unique } => {
                vec![alter_table(table, &format!("ADD {}", unique_def(unique)))]
            }
            Self::AddCheck { table, check } => {
                vec![alter_table(table, &format!("ADD {}", check_def(check)))]
            }
            Self::AddForeignKey { table, key } => {
                vec![alter_table(table, &format!("ADD {}", fk_def(key)))]
            }
            Self::DropConstraint { table, name } => {
                vec![alter_table(table, &format!("DROP CONSTRAINT {}", q(name)))]
            }
            Self::RenameConstraint { table, from, to } => {
                vec![alter_table(
                    table,
                    &format!("RENAME CONSTRAINT {} TO {}", q(from), q(to)),
                )]
            }
            Self::CreateIndex { table, index } => vec![create_index(table, index)],
            Self::DropIndex { table, name } => {
                vec![format!(
                    "DROP INDEX {}",
                    qn(&ObjectName::new(table.schema.clone(), name.clone()))
                )]
            }
            Self::RenameIndex { table, from, to } => vec![format!(
                "ALTER INDEX {} RENAME TO {}",
                qn(&ObjectName::new(table.schema.clone(), from.clone())),
                q(to)
            )],
            Self::CreateObject(o) => {
                vec![o.create.trim().trim_end_matches(';').trim_end().to_owned()]
            }
            Self::DropObject(o) => {
                vec![
                    o.drop
                        .as_deref()
                        .unwrap_or_default()
                        .trim()
                        .trim_end_matches(';')
                        .trim_end()
                        .to_owned(),
                ]
            }
        }
    }
}

/// `ALTER <kind> from RENAME TO ..` and, when the schema changes, `SET SCHEMA`.
fn rename_with_schema(kind: &str, from: &ObjectName, to: &ObjectName) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = from.clone();
    if from.name != to.name {
        out.push(format!(
            "ALTER {kind} {} RENAME TO {}",
            qn(from),
            q(&to.name)
        ));
        current.name.clone_from(&to.name);
    }
    if from.schema != to.schema {
        out.push(format!(
            "ALTER {kind} {} SET SCHEMA {}",
            qn(&current),
            q(&to.schema)
        ));
    }
    out
}
