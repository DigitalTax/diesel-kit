//! The catalog dump `check` compares and the test harness differentials use: one line per database object (schema,
//! enum, sequence, table, column, constraint, index, function, trigger, policy, view, extension), sorted, with
//! whitespace collapsed. Two databases hold the same schema when their lines are equal.
//!
//! `order ` (column order) and `idseq ` (identity sequence names) lines are documented drift: [`dump`] returns them,
//! [`is_drift`] tells them apart, and comparisons ignore them.

use postgres::Client;

/// The query behind [`dump`]; one text column per row.
pub const QUERY: &str = r"
SELECT regexp_replace(line, '\s+', ' ', 'g') FROM (
  SELECT 'schema ' || nspname AS line FROM pg_namespace
   WHERE nspname NOT LIKE 'pg\_%' AND nspname <> 'information_schema'
  UNION ALL
  SELECT 'enum ' || n.nspname || '.' || t.typname || ' [' ||
         coalesce((SELECT string_agg(e.enumlabel, '|' ORDER BY e.enumsortorder) FROM pg_enum e WHERE e.enumtypid = t.oid), '')
         || ']'
    FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace WHERE t.typtype = 'e'
  UNION ALL
  SELECT 'sequence ' || n.nspname || '.' || c.relname || ' ' || format_type(s.seqtypid, NULL) || ' start=' || s.seqstart
         || ' inc=' || s.seqincrement || ' min=' || s.seqmin || ' max=' || s.seqmax || ' cache=' || s.seqcache
         || ' cycle=' || s.seqcycle
    FROM pg_sequence s JOIN pg_class c ON c.oid = s.seqrelid JOIN pg_namespace n ON n.oid = c.relnamespace
   WHERE NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype IN ('i', 'a'))
  UNION ALL
  SELECT 'idseq ' || n.nspname || '.' || c.relname
    FROM pg_sequence s JOIN pg_class c ON c.oid = s.seqrelid JOIN pg_namespace n ON n.oid = c.relnamespace
   WHERE EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'i')
  UNION ALL
  SELECT 'table ' || n.nspname || '.' || c.relname || ' rls=' || c.relrowsecurity || ' acl=' || coalesce(c.relacl, acldefault('r', c.relowner))::text
    FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
   WHERE c.relkind IN ('r', 'p') AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\_toast%'
  UNION ALL
  SELECT 'column ' || n.nspname || '.' || c.relname || '.' || a.attname || ' ' || format_type(a.atttypid, a.atttypmod)
         || ' notnull=' || a.attnotnull || ' identity=' || a.attidentity::text || ' generated=' || a.attgenerated::text
         || ' default=' || coalesce(pg_get_expr(ad.adbin, ad.adrelid), '')
         || coalesce((SELECT ' seq=' || format_type(s.seqtypid, NULL) || '/' || s.seqstart || '/' || s.seqincrement || '/'
                             || s.seqmin || '/' || s.seqmax
                        FROM pg_depend d JOIN pg_sequence s ON s.seqrelid = d.objid
                       WHERE d.classid = 'pg_class'::regclass AND d.refobjid = c.oid AND d.refobjsubid = a.attnum
                         AND d.deptype = 'i'), '')
    FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace
    LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
   WHERE c.relkind IN ('r', 'p') AND a.attnum > 0 AND NOT a.attisdropped
     AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\_toast%'
  UNION ALL
  SELECT 'order ' || n.nspname || '.' || c.relname || ' ' || string_agg(a.attname, ',' ORDER BY a.attnum)
    FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace
   WHERE c.relkind IN ('r', 'p') AND a.attnum > 0 AND NOT a.attisdropped
     AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\_toast%'
   GROUP BY n.nspname, c.relname
  UNION ALL
  SELECT 'constraint ' || n.nspname || '.' || c.relname || ' ' || co.conname || ' ' || pg_get_constraintdef(co.oid)
    FROM pg_constraint co JOIN pg_class c ON c.oid = co.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace
   WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
  UNION ALL
  SELECT 'index ' || n.nspname || '.' || ic.relname || ' ' || pg_get_indexdef(i.indexrelid)
    FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid JOIN pg_namespace n ON n.oid = ic.relnamespace
   WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\_toast%'
  UNION ALL
  SELECT 'function ' || n.nspname || '.' || p.proname || '(' || pg_get_function_identity_arguments(p.oid) || ') '
         || pg_get_functiondef(p.oid)
    FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
   WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') AND p.prokind IN ('f', 'p')
     AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e')
  UNION ALL
  SELECT 'trigger ' || t.tgrelid::regclass || ' ' || t.tgname || ' ' || pg_get_triggerdef(t.oid)
    FROM pg_trigger t WHERE NOT t.tgisinternal
  UNION ALL
  SELECT 'policy ' || schemaname || '.' || tablename || ' ' || policyname || ' ' || permissive || ' '
         || array_to_string(roles, ',') || ' ' || cmd || ' ' || coalesce(qual, '') || ' ' || coalesce(with_check, '')
    FROM pg_policies
  UNION ALL
  SELECT 'view ' || schemaname || '.' || viewname || ' ' || definition FROM pg_views
   WHERE schemaname NOT IN ('pg_catalog', 'information_schema')
  UNION ALL
  SELECT 'extension ' || extname FROM pg_extension
) x ORDER BY 1;
";

/// Whether a line is drift (column order, identity sequence name) rather than schema.
#[must_use]
pub fn is_drift(line: &str) -> bool {
    line.starts_with("order ") || line.starts_with("idseq ")
}

/// The `kind schema.name` of a line (its first two words): the object it describes.
#[must_use]
pub fn object(line: &str) -> &str {
    let mut words = line.match_indices(' ').map(|(i, _)| i);
    match (words.next(), words.next()) {
        (Some(_), Some(end)) => &line[..end],
        _ => line,
    }
}

/// The catalog lines of the connected database, sorted, without diesel-kit's own `diesel_kit` schema (the table
/// `migrate` keeps).
///
/// # Errors
/// Any PostgreSQL error.
pub fn dump(client: &mut Client) -> Result<Vec<String>, postgres::Error> {
    let rows = client.query(QUERY, &[])?;
    Ok(rows
        .iter()
        .map(|r| r.get::<_, String>(0))
        .filter(|l| {
            let name = object(l).split(' ').nth(1).unwrap_or("");
            name != "diesel_kit" && !name.starts_with("diesel_kit.")
        })
        .collect())
}
