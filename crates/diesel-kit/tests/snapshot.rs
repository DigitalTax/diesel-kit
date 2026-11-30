//! Snapshot format v1 (`docs/snapshot.md`, issue #3): the document shape, the id chain, ordering, the round trip,
//! files and their layout, and hostile input on read. SQL normalization and literal defaults are in
//! `snapshot_sql.rs`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::needless_pass_by_value,
    clippy::format_collect,
    clippy::match_same_arms,
    clippy::cast_possible_wrap,
    clippy::range_plus_one,
    reason = "tests"
)]

mod common;
#[path = "fixtures/saas.rs"]
mod saas_model;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::known_failure;
use diesel_kit::model::{
    Check, Column, Deferral, Enum, ForeignKey, IdentityKind, Index, IndexColumn, IndexMethod,
    Literal, Model, NullsOrder, ObjectName, PrimaryKey, ReferentialAction, Sequence, SqlObject,
    SqlObjectKind, SqlType, Table, Unique,
};
use diesel_kit::schema;
use diesel_kit::snapshot::{
    CURRENT_VERSION, SNAPSHOT_FILE_NAME, SUPPORTED_VERSIONS, Snapshot, SnapshotError,
    SnapshotErrorKind as K,
};
use saas_model::saas;
use sha2::{Digest, Sha256};

// ---- helpers ---------------------------------------------------------------------------------------------------

fn public(name: &str) -> ObjectName {
    ObjectName::public(name)
}

fn snap(m: &Model) -> Snapshot {
    Snapshot::new(m, None).unwrap()
}

fn json(m: &Model) -> String {
    snap(m).to_json().unwrap()
}

/// xorshift64*: deterministic, no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

fn shuffle<T>(v: &mut [T], rng: &mut Rng) {
    for i in (1..v.len()).rev() {
        let j = rng.below(i + 1);
        v.swap(i, j);
    }
}

/// The same schema with every collection whose order carries no meaning shuffled.
fn scramble(m: &Model, rng: &mut Rng) -> Model {
    let mut m = m.clone();
    shuffle(&mut m.schemas, rng);
    shuffle(&mut m.enums, rng);
    shuffle(&mut m.sequences, rng);
    shuffle(&mut m.tables, rng);
    shuffle(&mut m.objects, rng);
    for o in &mut m.objects {
        shuffle(&mut o.depends_on, rng);
    }
    for t in &mut m.tables {
        shuffle(&mut t.uniques, rng);
        shuffle(&mut t.indexes, rng);
        shuffle(&mut t.checks, rng);
        shuffle(&mut t.foreign_keys, rng);
    }
    m
}

/// JSON without insignificant whitespace, keys in the order written (the doc's "compact-JSON").
fn compact(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let (mut in_str, mut escaped) = (false, false);
    for c in s.chars() {
        if in_str {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
            out.push(c);
        } else if !c.is_whitespace() {
            out.push(c);
        }
    }
    out
}

/// The `schema` value of a document written by `to_json` (the last key).
fn schema_part(doc: &str) -> &str {
    let key = "\n  \"schema\": ";
    let start = doc.find(key).unwrap() + key.len();
    &doc[start..doc.len() - 3]
}

/// `hex(SHA-256("diesel-kit snapshot v1" NUL prev NUL compact(schema)))`, computed from the doc, not the library.
fn id_for(prev: Option<&str>, schema_json: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"diesel-kit snapshot v1\0");
    h.update(prev.unwrap_or("").as_bytes());
    h.update(b"\0");
    h.update(compact(schema_json).as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn id_of(doc: &str) -> &str {
    let key = "\"id\": \"";
    let start = doc.find(key).unwrap() + key.len();
    &doc[start..start + 64]
}

fn prev_of(doc: &str) -> Option<String> {
    // text, not a JSON parse: some tests feed documents nested deeper than serde_json's recursion limit
    let key = "\"prev_id\": ";
    let rest = &doc[doc.find(key).unwrap() + key.len()..];
    rest.strip_prefix('"')
        .map(|r| r[..r.find('"').unwrap()].to_owned())
}

/// Replaces the document's id with the one the format prescribes for its (possibly edited) content.
fn reid(doc: &str) -> String {
    let id = id_for(prev_of(doc).as_deref(), schema_part(doc));
    doc.replacen(id_of(doc), &id, 1)
}

fn err(json: &str) -> SnapshotError {
    match Snapshot::from_json(json) {
        Ok(_) => panic!("accepted: {json:.300}"),
        Err(e) => e,
    }
}

fn path(e: &SnapshotError) -> Option<&str> {
    e.json_path.as_deref()
}

/// A fresh empty directory under the system temp dir (no `tempfile` dependency).
fn temp_dir(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("diesel-kit-snapshot-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// One table with every optional part, used by the round-trip and wire tests.
fn rich_model() -> Model {
    Model::new()
        .with_schema("billing")
        .with_enum(Enum::new(
            ObjectName::new("billing", "status"),
            ["draft", "paid", "void"],
        ))
        .with_sequence(
            Sequence::new(ObjectName::new("billing", "invoice_no"))
                .start(1000)
                .increment(-1)
                .min_value(i64::MIN)
                .max_value(i64::MAX)
                .cache(10)
                .cycle(),
        )
        .with_table(
            Table::new(public("customers"))
                .column(Column::new("id", SqlType::Uuid).not_null())
                .primary_key(PrimaryKey::new(["id"])),
        )
        .with_table(
            Table::new(ObjectName::new("billing", "invoices"))
                .column(
                    Column::new("id", SqlType::BigInt)
                        .not_null()
                        .identity(IdentityKind::Always),
                )
                .column(Column::new("customer_id", SqlType::Uuid).not_null())
                .column(
                    Column::new(
                        "status",
                        SqlType::Enum(ObjectName::new("billing", "status")),
                    )
                    .not_null()
                    .default_literal("draft"),
                )
                .column(
                    Column::new(
                        "total",
                        SqlType::Numeric {
                            precision: Some(12),
                            scale: Some(2),
                        },
                    )
                    .default_literal(Literal::Number("0.00".into())),
                )
                .column(
                    Column::new("tags", SqlType::Text.array())
                        .not_null()
                        .default_sql("'{}'"),
                )
                .column(
                    Column::new(
                        "issued",
                        SqlType::Timestamp {
                            precision: Some(3),
                            with_time_zone: true,
                        },
                    )
                    .default_sql("now()"),
                )
                .column(Column::new("doubled", SqlType::BigInt).generated_always_as("id * 2"))
                .primary_key(PrimaryKey::new(["id"]))
                .unique(Unique::new(["customer_id", "id"]).nulls_not_distinct())
                .index(
                    Index::new(
                        "invoices_search_idx",
                        [
                            IndexColumn::expression("lower(status::text)")
                                .desc()
                                .nulls(NullsOrder::Last),
                            IndexColumn::column("customer_id").opclass("uuid_ops"),
                        ],
                    )
                    .unique()
                    .method(IndexMethod::Btree)
                    .where_clause("total > 0")
                    .include(["tags", "issued"]),
                )
                .index(
                    Index::new("invoices_tags_idx", [IndexColumn::column("tags")])
                        .method(IndexMethod::Gin),
                )
                .check(Check::new("invoices_total_check", "total >= 0"))
                .foreign_key(
                    ForeignKey::new(["customer_id"], public("customers"), ["id"])
                        .on_delete(ReferentialAction::Cascade)
                        .on_update(ReferentialAction::SetDefault)
                        .deferrable(Deferral::InitiallyDeferred),
                )
                .row_level_security(),
        )
        .with_object(
            SqlObject::new(
                ObjectName::new("billing", "touch"),
                SqlObjectKind::Function,
                "CREATE FUNCTION billing.touch() ...",
            )
            .drop_sql("DROP FUNCTION billing.touch()")
            .depends_on([ObjectName::new("billing", "invoices"), public("customers")]),
        )
}

// ---- document --------------------------------------------------------------------------------------------------

#[test]
fn empty_model_writes_the_documented_skeleton() {
    let doc = json(&Model::new());
    let schema = "{\"schemas\":[],\"enums\":[],\"sequences\":[],\"tables\":[],\"objects\":[]}";
    let id = id_for(None, schema);
    let expected = format!(
        "{{\n  \"version\": 1,\n  \"id\": \"{id}\",\n  \"prev_id\": null,\n  \"schema\": {{\n    \"schemas\": [],\n    \"enums\": [],\n    \"sequences\": [],\n    \"tables\": [],\n    \"objects\": []\n  }}\n}}\n"
    );
    assert_eq!(doc, expected);
    assert_eq!(CURRENT_VERSION, 1);
    assert_eq!(SUPPORTED_VERSIONS, [1]);
}

#[test]
fn golden_small_schema() {
    let model = schema! {
        enum status { "draft", "paid" }
        table invoices {
            id: uuid().primary_key().default_sql("gen_random_uuid()"),
            number: varchar(32).not_null(),
            total: numeric(10, 2).not_null().default(0),
            status: status().not_null().default("draft"),
            note: text(),
            check("invoices_total_check", "(Total >= 0)"),
            index("invoices_number_idx", [number]),
        }
    };
    let doc = json(&model);
    let body = r#"{
    "schemas": [],
    "enums": [
      {
        "schema": "public",
        "name": "status",
        "values": [
          "draft",
          "paid"
        ]
      }
    ],
    "sequences": [],
    "tables": [
      {
        "schema": "public",
        "name": "invoices",
        "columns": [
          {
            "name": "id",
            "type": "uuid",
            "not_null": true,
            "default": {
              "sql": "gen_random_uuid()"
            }
          },
          {
            "name": "number",
            "type": {
              "varchar": 32
            },
            "not_null": true
          },
          {
            "name": "total",
            "type": {
              "numeric": {
                "precision": 10,
                "scale": 2
              }
            },
            "not_null": true,
            "default": {
              "sql": "0"
            }
          },
          {
            "name": "status",
            "type": {
              "enum": {
                "schema": "public",
                "name": "status"
              }
            },
            "not_null": true,
            "default": {
              "sql": "'draft'"
            }
          },
          {
            "name": "note",
            "type": "text"
          }
        ],
        "primary_key": {
          "name": "invoices_pkey",
          "columns": [
            "id"
          ]
        },
        "indexes": [
          {
            "name": "invoices_number_idx",
            "columns": [
              {
                "key": {
                  "column": "number"
                },
                "order": "asc"
              }
            ],
            "method": "btree"
          }
        ],
        "checks": [
          {
            "name": "invoices_total_check",
            "expression": "total >= 0"
          }
        ]
      }
    ],
    "objects": []
  }"#;
    let expected = format!(
        "{{\n  \"version\": 1,\n  \"id\": \"{}\",\n  \"prev_id\": null,\n  \"schema\": {body}\n}}\n",
        id_for(None, body)
    );
    assert_eq!(doc, expected);
}

#[test]
fn output_is_pretty_deterministic_and_machine_free() {
    let model = saas();
    let a = json(&model);
    let b = json(&model.clone());
    assert_eq!(a, b);
    assert!(
        a.ends_with("}\n") && !a.ends_with("\n\n"),
        "exactly one trailing newline"
    );
    assert!(!a.contains('\r') && !a.contains('\t'));
    // two-space indentation: every indent is a multiple of two spaces
    for line in a.lines() {
        let indent = line.len() - line.trim_start_matches(' ').len();
        assert_eq!(indent % 2, 0, "{line}");
    }
    let lower = a.to_lowercase();
    for machine in [
        std::env::temp_dir().display().to_string().to_lowercase(),
        env!("CARGO_MANIFEST_DIR").to_lowercase(),
        "generated_at".to_owned(),
        "created_at\":".to_owned(),
    ] {
        assert!(
            !lower.contains(&machine),
            "machine data `{machine}` in snapshot"
        );
    }
    // keys of the document in the documented order
    let order: Vec<usize> = ["\"version\"", "\"id\"", "\"prev_id\"", "\"schema\""]
        .iter()
        .map(|k| a.find(k).unwrap())
        .collect();
    assert!(order.windows(2).all(|w| w[0] < w[1]));
    assert!(a.starts_with("{\n  \"version\": 1,\n  \"id\": \""));
}

#[test]
fn every_named_item_writes_schema_and_name_even_for_public() {
    let doc = json(&rich_model());
    let v: serde_json::Value = serde_json::from_str(&doc).unwrap();
    for kind in ["enums", "sequences", "tables", "objects"] {
        for item in v["schema"][kind].as_array().unwrap() {
            assert!(
                item["schema"].is_string() && item["name"].is_string(),
                "{kind}: {item}"
            );
        }
    }
    assert_eq!(v["schema"]["tables"][1]["schema"], "public");
}

#[test]
fn optional_keys_are_omitted_when_empty_false_or_absent() {
    let doc = json(
        &Model::new()
            .with_table(Table::new(public("t")).column(Column::new("a", SqlType::Integer))),
    );
    let v: serde_json::Value = serde_json::from_str(&doc).unwrap();
    let t = v["schema"]["tables"][0].as_object().unwrap();
    assert_eq!(t.keys().collect::<Vec<_>>(), ["columns", "name", "schema"]);
    let c = t["columns"][0].as_object().unwrap();
    assert_eq!(c.keys().collect::<Vec<_>>(), ["name", "type"]);
    let s = json(&Model::new().with_sequence(Sequence::new(public("s"))));
    assert!(s.contains("\"sequences\": [\n      {\n        \"schema\": \"public\",\n        \"name\": \"s\"\n      }\n    ]"));
}

#[test]
fn optional_type_parameters_are_omitted_too() {
    // docs/snapshot.md: "Optional keys are omitted when empty/false/absent."
    let model = Model::new().with_table(
        Table::new(public("t"))
            .column(Column::new(
                "a",
                SqlType::Numeric {
                    precision: None,
                    scale: None,
                },
            ))
            .column(Column::new(
                "b",
                SqlType::Time {
                    precision: None,
                    with_time_zone: false,
                },
            ))
            .column(Column::new("c", SqlType::Interval { precision: None })),
    );
    let doc = json(&model);
    known_failure("snapshot.type_params_null_or_false_written", || {
        // the only `null` is the documented `"prev_id": null`
        assert_eq!(doc.matches("null").count(), 1, "{doc}");
        assert!(!doc.contains("false"), "{doc}");
    });
}

// ---- id and prev_id --------------------------------------------------------------------------------------------

#[test]
fn id_is_the_documented_hash_of_parent_and_content() {
    let model = saas();
    let first = snap(&model);
    let doc = first.to_json().unwrap();
    assert_eq!(first.id, id_for(None, schema_part(&doc)));
    assert!(
        first.id.len() == 64
            && first
                .id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    assert_eq!(id_of(&doc), first.id);

    let second = Snapshot::new(&model, Some(first.id.clone())).unwrap();
    let doc2 = second.to_json().unwrap();
    assert_eq!(second.prev_id.as_deref(), Some(first.id.as_str()));
    assert_eq!(second.id, id_for(Some(&first.id), schema_part(&doc2)));
    assert_ne!(
        second.id, first.id,
        "a schema that returns to an earlier state still gets a new id"
    );
    assert!(doc2.contains(&format!("\"prev_id\": \"{}\"", first.id)));
    // same parent and content: same id on any run
    assert_eq!(
        Snapshot::new(&model, Some(first.id.clone())).unwrap(),
        second
    );
    // content change, same parent: different id
    let mut changed = model.clone();
    changed.tables[0].columns[0].not_null = !changed.tables[0].columns[0].not_null;
    assert_ne!(
        Snapshot::new(&changed, Some(first.id.clone())).unwrap().id,
        second.id
    );
}

#[test]
fn new_rejects_a_prev_id_of_the_wrong_shape() {
    let good = "a".repeat(64);
    assert!(Snapshot::new(&Model::new(), Some(good)).is_ok());
    for bad in [
        String::new(),
        "A".repeat(64),
        "a".repeat(63),
        "a".repeat(65),
        "g".repeat(64),
        format!(" {}", "a".repeat(63)),
        "é".repeat(32),
        "０".repeat(64),
    ] {
        let e = Snapshot::new(&Model::new(), Some(bad.clone())).unwrap_err();
        assert!(matches!(e.kind, K::BadId(_)), "{bad:?}: {e:?}");
        assert_eq!(path(&e), Some("prev_id"), "{bad:?}");
    }
}

#[test]
fn new_does_not_validate_the_model() {
    let broken = Model::new()
        .with_table(
            Table::new(public("t"))
                .column(Column::new("a", SqlType::Integer))
                .column(Column::new("a", SqlType::Text))
                .foreign_key(ForeignKey::new(["missing"], public("nowhere"), ["x"]))
                .check(Check::new("", "")),
        )
        .with_table(Table::new(public("t")));
    assert!(broken.validate().is_err());
    let s = Snapshot::new(&broken, None).unwrap();
    assert_eq!(Snapshot::from_json(&s.to_json().unwrap()).unwrap(), s);
}

// ---- ordering --------------------------------------------------------------------------------------------------

#[test]
fn saas_schema_declared_in_any_order_gives_byte_identical_snapshots() {
    let model = saas();
    let reference = json(&model);
    for seed in 1..=25_u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let scrambled = scramble(&model, &mut rng);
        assert_eq!(json(&scrambled), reference, "seed {seed}");
    }
}

#[test]
fn macro_declarations_in_different_order_give_byte_identical_snapshots() {
    let a = schema! {
        schema billing;
        enum billing.status { "draft", "paid" }
        sequence billing.n { start = 10 }
        table customers {
            id: uuid().primary_key(),
            email: text().not_null(),
            index("customers_email_idx", [email]),
            check("customers_email_check", "email <> ''"),
        }
        table billing.invoices {
            id: bigint().primary_key(),
            customer_id: uuid().not_null().references(customers.id),
            status: billing.status().not_null(),
            index("invoices_customer_idx", [customer_id]),
            index("invoices_status_idx", [status]),
            check("invoices_b_check", "id > 0"),
            check("invoices_a_check", "id < 1000000"),
        }
    };
    let b = schema! {
        table billing.invoices {
            id: bigint().primary_key(),
            customer_id: uuid().not_null().references(customers.id),
            status: billing.status().not_null(),
            check("invoices_a_check", "ID<1000000"),
            check("invoices_b_check", "(id>0)"),
            index("invoices_status_idx", [status]),
            index("invoices_customer_idx", [customer_id]),
        }
        sequence billing.n { start = 10 }
        table customers {
            id: uuid().primary_key(),
            email: text().not_null(),
            check("customers_email_check", "email<>''"),
            index("customers_email_idx", [email]),
        }
        enum billing.status { "draft", "paid" }
        schema billing;
    };
    assert_eq!(json(&a), json(&b));
}

#[test]
fn unordered_collections_are_sorted_by_byte_order_of_the_name() {
    let t = |s: &str, n: &str| Table::new(ObjectName::new(s, n));
    let model = Model::new()
        .with_schema("zeta")
        .with_schema("Alpha")
        .with_schema("alpha")
        .with_table(
            t("public", "b")
                .column(Column::new("x", SqlType::Integer))
                .index(Index::new("b_z_idx", [IndexColumn::column("x")]))
                .index(Index::new("B_idx", [IndexColumn::column("x")]))
                .index(Index::new("b_a_idx", [IndexColumn::column("x")]))
                .check(Check::new("c2", "x > 2"))
                .check(Check::new("c10", "x > 10"))
                .unique(Unique::new(["x"]).named("u_b"))
                .unique(Unique::new(["x"]).named("u_a"))
                .foreign_key(ForeignKey::new(["x"], public("a"), ["x"]).named("fk_z"))
                .foreign_key(ForeignKey::new(["x"], public("a"), ["x"]).named("fk_a")),
        )
        .with_table(t("public", "a"))
        .with_table(t("audit", "z"))
        .with_table(t("public", "B"))
        .with_table(t("public", "é"))
        .with_enum(Enum::new(public("e2"), ["x"]))
        .with_enum(Enum::new(public("e1"), ["x"]))
        .with_sequence(Sequence::new(public("s2")))
        .with_sequence(Sequence::new(public("s1")))
        .with_object(
            SqlObject::new(public("o2"), SqlObjectKind::View, "v").depends_on([
                public("b"),
                public("a"),
                ObjectName::new("audit", "z"),
            ]),
        )
        .with_object(SqlObject::new(public("o1"), SqlObjectKind::View, "v"));
    let v: serde_json::Value = serde_json::from_str(&json(&model)).unwrap();
    let names = |arr: &serde_json::Value| -> Vec<String> {
        arr.as_array()
            .unwrap()
            .iter()
            .map(|i| match (i.get("schema"), i.get("name")) {
                (Some(s), Some(n)) => format!("{}.{}", s.as_str().unwrap(), n.as_str().unwrap()),
                (None, Some(n)) => n.as_str().unwrap().to_owned(),
                _ => i.as_str().unwrap().to_owned(),
            })
            .collect()
    };
    let s = &v["schema"];
    assert_eq!(names(&s["schemas"]), ["Alpha", "alpha", "zeta"]);
    assert_eq!(
        names(&s["tables"]),
        ["audit.z", "public.B", "public.a", "public.b", "public.é"]
    );
    assert_eq!(names(&s["enums"]), ["public.e1", "public.e2"]);
    assert_eq!(names(&s["sequences"]), ["public.s1", "public.s2"]);
    assert_eq!(names(&s["objects"]), ["public.o1", "public.o2"]);
    assert_eq!(
        names(&s["objects"][1]["depends_on"]),
        ["audit.z", "public.a", "public.b"]
    );
    let b = &s["tables"][3];
    assert_eq!(names(&b["indexes"]), ["B_idx", "b_a_idx", "b_z_idx"]);
    assert_eq!(names(&b["checks"]), ["c10", "c2"]);
    assert_eq!(names(&b["uniques"]), ["u_a", "u_b"]);
    assert_eq!(names(&b["foreign_keys"]), ["fk_a", "fk_z"]);
}

#[test]
fn meaningful_order_is_kept_and_changes_the_snapshot() {
    let base = rich_model();
    let reference = json(&base);
    let tweak = |f: &dyn Fn(&mut Model)| {
        let mut m = base.clone();
        f(&mut m);
        let s = snap(&m);
        let doc = s.to_json().unwrap();
        assert_ne!(doc, reference);
        // and the reordered thing survives the round trip as written
        assert_eq!(Snapshot::from_json(&doc).unwrap().model, s.model);
        s.model
    };
    let inv = |m: &Model| {
        m.find_table(&ObjectName::new("billing", "invoices"))
            .unwrap()
            .clone()
    };
    let tix = |m: &mut Model| {
        m.tables
            .iter()
            .position(|t| t.name.name == "invoices")
            .unwrap()
    };

    let m = tweak(&|m| {
        let i = tix(m);
        m.tables[i].columns.swap(0, 1);
    });
    assert_eq!(inv(&m).columns[0].name, "customer_id");
    let m = tweak(&|m| m.enums[0].values.reverse());
    assert_eq!(m.enums[0].values, ["void", "paid", "draft"]);
    let m = tweak(&|m| {
        let i = tix(m);
        m.tables[i].uniques[0].columns.reverse();
    });
    assert_eq!(inv(&m).uniques[0].columns, ["id", "customer_id"]);
    let m = tweak(&|m| {
        let i = tix(m);
        m.tables[i].indexes[0].columns.reverse();
    });
    assert_eq!(
        inv(&m).indexes[0].columns[0].opclass.as_deref(),
        Some("uuid_ops")
    );
    let m = tweak(&|m| {
        let i = tix(m);
        m.tables[i].indexes[0].include.reverse();
    });
    assert_eq!(inv(&m).indexes[0].include, ["issued", "tags"]);
    let m = tweak(&|m| {
        let i = tix(m);
        m.tables[i].foreign_keys[0].columns = vec!["id".into(), "customer_id".into()];
        m.tables[i].foreign_keys[0].referenced_columns = vec!["b".into(), "a".into()];
    });
    assert_eq!(inv(&m).foreign_keys[0].referenced_columns, ["b", "a"]);
    let m = tweak(&|m| {
        let i = tix(m);
        m.tables[i].primary_key = Some(PrimaryKey::new(["id", "customer_id"]).named("pk"));
    });
    let m2 = tweak(&|m| {
        let i = tix(m);
        m.tables[i].primary_key = Some(PrimaryKey::new(["customer_id", "id"]).named("pk"));
    });
    assert_ne!(json(&m), json(&m2));
}

// ---- round trip ------------------------------------------------------------------------------------------------

#[test]
fn saas_round_trips_losslessly_and_is_a_fixed_point() {
    let model = saas();
    let s = snap(&model);
    let doc = s.to_json().unwrap();
    let back = Snapshot::from_json(&doc).unwrap();
    assert_eq!(back, s);
    assert_eq!(back.model.validate(), Ok(()));
    assert_eq!(
        Snapshot::new(&back.model, None).unwrap().to_json().unwrap(),
        doc
    );
    // the canonical model keeps every table and column
    assert_eq!(back.model.tables.len(), model.tables.len());
    let cols = |m: &Model| m.tables.iter().map(|t| t.columns.len()).sum::<usize>();
    assert_eq!(cols(&back.model), cols(&model));
}

#[test]
fn rich_model_round_trips_every_optional_part() {
    let s = snap(&rich_model());
    let back = Snapshot::from_json(&s.to_json().unwrap()).unwrap();
    assert_eq!(back, s);
    let inv = back
        .model
        .find_table(&ObjectName::new("billing", "invoices"))
        .unwrap();
    let ix = &inv.indexes[0];
    assert!(ix.unique && ix.where_clause.as_deref() == Some("total > 0"));
    assert_eq!(ix.columns[0].nulls, Some(NullsOrder::Last));
    assert_eq!(
        inv.foreign_keys[0].deferral,
        Some(Deferral::InitiallyDeferred)
    );
    assert_eq!(inv.foreign_keys[0].on_update, ReferentialAction::SetDefault);
    assert_eq!(inv.columns[0].identity, Some(IdentityKind::Always));
    assert_eq!(inv.columns[6].generated.as_deref(), Some("id * 2"));
    assert!(inv.rls_enabled && inv.uniques[0].nulls_not_distinct);
    let seq = &back.model.sequences[0];
    assert_eq!(
        (seq.min_value, seq.max_value, seq.increment, seq.cycle),
        (Some(i64::MIN), Some(i64::MAX), Some(-1), true)
    );
    assert_eq!(
        back.model.objects[0].drop.as_deref(),
        Some("DROP FUNCTION billing.touch()")
    );
}

#[test]
fn renamed_from_hints_are_never_written() {
    let plain = rich_model();
    let mut hinted = plain.clone();
    hinted.enums[0] = hinted.enums[0].clone().renamed_from("old_status");
    for t in &mut hinted.tables {
        *t = t.clone().renamed_from(format!("old_{}", t.name.name));
        for c in &mut t.columns {
            *c = c.clone().renamed_from(format!("old_{}", c.name));
        }
    }
    let doc = json(&hinted);
    assert_eq!(doc, json(&plain));
    assert!(!doc.contains("renamed") && !doc.contains("old_"));
    let back = Snapshot::from_json(&doc).unwrap().model;
    assert!(back.enums.iter().all(|e| e.renamed_from.is_none()));
    assert!(back.tables.iter().all(|t| t.renamed_from.is_none() && t.columns.iter().all(|c| c.renamed_from.is_none())));
}

#[test]
fn custom_types_and_raw_sql_are_stored_verbatim() {
    let raw = "CREATE  FUNCTION f() RETURNS int AS $$ SELECT  1 -- x\n $$ LANGUAGE sql";
    let model = Model::new()
        .with_table(
            Table::new(public("t")).column(Column::new("v", SqlType::Custom("VECTOR( 3 )".into()))),
        )
        .with_object(
            SqlObject::new(public("f"), SqlObjectKind::Function, raw)
                .drop_sql("DROP  FUNCTION f()"),
        );
    let back = Snapshot::from_json(&json(&model)).unwrap().model;
    assert_eq!(
        back.tables[0].columns[0].ty,
        SqlType::Custom("VECTOR( 3 )".into())
    );
    assert_eq!(back.objects[0].create, raw);
    assert_eq!(back.objects[0].drop.as_deref(), Some("DROP  FUNCTION f()"));
}

#[test]
fn index_methods_round_trip() {
    for method in [
        IndexMethod::Btree,
        IndexMethod::Hash,
        IndexMethod::Gist,
        IndexMethod::SpGist,
        IndexMethod::Gin,
        IndexMethod::Brin,
        IndexMethod::Other("rum".into()),
    ] {
        let m = Model::new().with_table(
            Table::new(public("t"))
                .column(Column::new("a", SqlType::Integer))
                .index(Index::new("i", [IndexColumn::column("a")]).method(method.clone())),
        );
        let s = snap(&m);
        assert_eq!(
            Snapshot::from_json(&s.to_json().unwrap()).unwrap(),
            s,
            "{method:?}"
        );
    }
}

#[test]
fn other_index_method_with_a_builtin_or_uppercase_name_round_trips() {
    // `IndexMethod::Other` is public; the round trip must be lossless for any model `Snapshot::new` accepts
    for (name, id) in [
        ("btree", "snapshot.index_method_other_btree"),
        ("GIN", "snapshot.index_method_other_gin"),
        ("Rum", "snapshot.index_method_other_rum"),
    ] {
        let m = Model::new().with_table(
            Table::new(public("t"))
                .column(Column::new("a", SqlType::Integer))
                .index(
                    Index::new("i", [IndexColumn::column("a")])
                        .method(IndexMethod::Other(name.into())),
                ),
        );
        let s = snap(&m);
        let back = Snapshot::from_json(&s.to_json().unwrap()).unwrap();
        known_failure(id, || {
            assert_eq!(back, s, "Other({name:?}) did not survive the round trip");
        });
    }
}

#[test]
fn nested_array_types_collapse_to_one_level() {
    let one = Model::new()
        .with_table(Table::new(public("t")).column(Column::new("a", SqlType::Integer.array())));
    let three = Model::new().with_table(
        Table::new(public("t")).column(Column::new("a", SqlType::Integer.array().array().array())),
    );
    let s = snap(&three);
    assert_eq!(s.model.tables[0].columns[0].ty, SqlType::Integer.array());
    assert_eq!(s.to_json().unwrap(), json(&one));
    // a nested array written by hand (with a valid id) is not canonical
    let nested = json(&one).replacen(
        "\"array\": \"integer\"",
        "\"array\": {\n                \"array\": \"integer\"\n              }",
        1,
    );
    assert_ne!(nested, json(&one));
}

#[test]
fn a_nested_array_type_that_can_be_written_can_be_read() {
    // model -> snapshot -> model must be lossless; serde_json's 128-level recursion limit stops the reader first
    let mut ty = SqlType::Integer;
    for _ in 0..130 {
        ty = ty.array();
    }
    let m = Model::new().with_table(Table::new(public("t")).column(Column::new("a", ty)));
    let s = snap(&m);
    let doc = s.to_json().unwrap();
    known_failure("snapshot.deep_array_type_unreadable", || {
        assert_eq!(Snapshot::from_json(&doc).unwrap(), s);
    });
}

// ---- files and layout ------------------------------------------------------------------------------------------

#[test]
fn write_and_read_in_the_documented_layout() {
    assert_eq!(SNAPSHOT_FILE_NAME, "snapshot.json");
    let root = temp_dir("layout");
    let first = snap(&rich_model());
    let mut second_model = rich_model();
    second_model.tables[0]
        .columns
        .push(Column::new("name", SqlType::Text));
    let second = Snapshot::new(&second_model, Some(first.id.clone())).unwrap();
    for (dir, s) in [("0001_init", &first), ("0002_add_name", &second)] {
        let folder = root.join("migrations").join(dir);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("migration.sql"), "-- sql\n").unwrap();
        let file = folder.join(SNAPSHOT_FILE_NAME);
        s.write(&file).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            s.to_json().unwrap()
        );
        assert_eq!(&Snapshot::read(&file).unwrap(), s);
    }
    let latest = Snapshot::read(root.join("migrations/0002_add_name/snapshot.json")).unwrap();
    let parent = Snapshot::read(root.join("migrations/0001_init/snapshot.json")).unwrap();
    assert_eq!(latest.prev_id.as_deref(), Some(parent.id.as_str()));
    // write replaces the file
    let file = root.join("migrations/0001_init/snapshot.json");
    second.write(&file).unwrap();
    assert_eq!(Snapshot::read(&file).unwrap(), second);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn file_errors_name_the_file() {
    let root = temp_dir("errors");
    let missing = root.join("nope/snapshot.json");
    let e = Snapshot::read(&missing).unwrap_err();
    assert!(matches!(e.kind, K::Io(_)));
    assert_eq!(e.file.as_deref(), Some(missing.as_path()));
    assert!(e.to_string().contains(&missing.display().to_string()));

    let e = snap(&Model::new()).write(&missing).unwrap_err();
    assert!(matches!(e.kind, K::Io(_)));
    assert_eq!(e.file.as_deref(), Some(missing.as_path()));

    let e = Snapshot::read(&root).unwrap_err();
    assert_eq!(e.file.as_deref(), Some(root.as_path()));

    let bad = root.join("snapshot.json");
    std::fs::write(&bad, [0xff, 0xfe, 0x00, 0x7b]).unwrap();
    let e = Snapshot::read(&bad).unwrap_err();
    assert_eq!(e.file.as_deref(), Some(bad.as_path()));

    // a content error inside a file: the file and the JSON path
    let doc =
        json(&rich_model()).replacen("\"expression\": \"total >= 0\"", "\"expression\": 5", 1);
    std::fs::write(&bad, &doc).unwrap();
    let e = Snapshot::read(&bad).unwrap_err();
    assert!(matches!(e.kind, K::Malformed(_)), "{e:?}");
    assert_eq!(e.file.as_deref(), Some(bad.as_path()));
    assert_eq!(path(&e), Some("schema.tables[0].checks[0].expression"));
    let shown = e.to_string();
    assert!(
        shown.contains(&bad.display().to_string())
            && shown.contains("schema.tables[0].checks[0].expression"),
        "{shown}"
    );

    // a bad id inside a file
    let doc = json(&rich_model()).replacen("\"total >= 0\"", "\"total >= 1\"", 1);
    std::fs::write(&bad, &doc).unwrap();
    let e = Snapshot::read(&bad).unwrap_err();
    assert!(matches!(e.kind, K::BadId(_)));
    assert_eq!(
        (e.file.as_deref(), path(&e)),
        (Some(bad.as_path()), Some("id"))
    );
    let _ = std::fs::remove_dir_all(root);
}

// ---- hostile input on read -------------------------------------------------------------------------------------

#[test]
fn garbage_and_truncations_are_errors_not_panics() {
    for junk in [
        "",
        " ",
        "\n",
        "{",
        "}",
        "null",
        "[]",
        "1",
        "\"x\"",
        "true",
        "{}",
        "{\"version\":}",
        "\u{0}",
        "{\"version\":1",
        "\u{1F600}",
        "{\"version\":1,}",
    ] {
        let e = err(junk);
        assert!(matches!(e.kind, K::Malformed(_)), "{junk:?}: {e:?}");
    }
    let doc = json(&rich_model());
    for cut in (0..doc.len() - 2).filter(|i| doc.is_char_boundary(*i)) {
        assert!(
            Snapshot::from_json(&doc[..cut]).is_err(),
            "prefix of {cut} bytes accepted"
        );
    }
    // seeded byte noise: never a panic; accepted only if the content is untouched
    let mut rng = Rng(42);
    let original = Snapshot::from_json(&doc).unwrap();
    for _ in 0..2000 {
        let mut bytes = doc.clone().into_bytes();
        let at = rng.below(bytes.len());
        bytes[at] = *rng.pick(b" {}[]\":,0123456789abcdefnultrsx\\\n");
        if let Ok(text) = String::from_utf8(bytes)
            && let Ok(s) = Snapshot::from_json(&text)
        {
            assert_eq!(s, original, "changed content accepted: {text}");
        }
    }
}

#[test]
fn duplicate_keys_are_rejected() {
    let doc = json(&rich_model());
    let cases = [
        doc.replacen("\"version\": 1,", "\"version\": 1,\n  \"version\": 1,", 1),
        doc.replacen(
            "\"prev_id\": null,",
            "\"prev_id\": null,\n  \"prev_id\": null,",
            1,
        ),
        doc.replacen(
            "\"total >= 0\"",
            "\"total >= 0\", \"expression\": \"total >= 0\"",
            1,
        ),
        doc.replacen(
            "\"sql\": \"now()\"",
            "\"sql\": \"now()\", \"sql\": \"now()\"",
            1,
        ),
        doc.replacen("\"schemas\": [", "\"schemas\": [], \"schemas\": [", 1),
    ];
    for (i, case) in cases.iter().enumerate() {
        assert_ne!(case, &doc, "case {i} did not apply");
        assert!(matches!(err(&reid(case)).kind, K::Malformed(_)), "case {i}");
    }
}

#[test]
fn unknown_keys_are_rejected_at_every_level() {
    let doc = json(&rich_model());
    let cases = [
        (
            "\"version\": 1,",
            "\"version\": 1,\n  \"generated_at\": \"2026-11-30\",",
            None,
        ),
        (
            "\"schemas\": [",
            "\"__proto__\": {}, \"schemas\": [",
            Some("schema.__proto__"),
        ),
        (
            "\"name\": \"customers\",",
            "\"name\": \"customers\", \"constructor\": 1,",
            Some("schema.tables[1].constructor"),
        ),
        (
            "\"name\": \"total\",",
            "\"name\": \"total\", \"comment\": \"x\",",
            Some("schema.tables[0].columns[3].comment"),
        ),
        (
            "\"order\": \"desc\"",
            "\"order\": \"desc\", \"collation\": \"C\"",
            Some("schema.tables[0].indexes[0].columns[0].collation"),
        ),
        (
            "\"on_delete\": \"cascade\"",
            "\"on_delete\": \"cascade\", \"match\": \"full\"",
            Some("schema.tables[0].foreign_keys[0].match"),
        ),
        (
            "\"cycle\": true",
            "\"cycle\": true, \"owned_by\": \"x\"",
            Some("schema.sequences[0].owned_by"),
        ),
        (
            "\"kind\": \"function\"",
            "\"kind\": \"function\", \"owner\": \"x\"",
            Some("schema.objects[0].owner"),
        ),
        (
            "\"values\": [",
            "\"comment\": 1, \"values\": [",
            Some("schema.enums[0].comment"),
        ),
    ];
    for (from, to, at) in cases {
        let case = reid(&doc.replacen(from, to, 1));
        assert_ne!(case, doc, "{from} did not apply");
        let e = err(&case);
        assert!(matches!(e.kind, K::Malformed(_)), "{to}: {e:?}");
        if let Some(at) = at {
            assert_eq!(path(&e), Some(at), "{to}");
        }
    }
}

#[test]
fn unknown_keys_inside_a_type_are_rejected() {
    let doc = json(&rich_model());
    // the id is left as written: the reader drops the key before hashing, so the edit goes unnoticed
    let case = doc.replacen("\"scale\": 2", "\"scale\": 2,\n \"collation\": \"C\"", 1);
    assert_ne!(case, doc);
    known_failure("snapshot.type_unknown_key_accepted", || {
        let r = Snapshot::from_json(&case);
        assert!(
            matches!(
                r,
                Err(SnapshotError {
                    kind: K::Malformed(_),
                    ..
                })
            ),
            "accepted an unknown key inside `numeric`: {r:?}"
        );
    });
}

#[test]
fn wrong_types_and_values_name_the_json_path() {
    let doc = json(&rich_model());
    let cases = [
        (
            "\"total >= 0\"",
            "5",
            "schema.tables[0].checks[0].expression",
        ),
        (
            "\"on_delete\": \"cascade\"",
            "\"on_delete\": \"explode\"",
            "schema.tables[0].foreign_keys[0].on_delete",
        ),
        (
            "\"type\": \"uuid\"",
            "\"type\": \"uuid2\"",
            "schema.tables[0].columns[1].type",
        ),
        (
            "\"not_null\": true",
            "\"not_null\": \"yes\"",
            "schema.tables[0].columns[0].not_null",
        ),
        (
            "\"start\": 1000",
            "\"start\": 9223372036854775808",
            "schema.sequences[0].start",
        ),
        (
            "\"start\": 1000",
            "\"start\": 1e3",
            "schema.sequences[0].start",
        ),
        (
            "\"start\": 1000",
            "\"start\": -9223372036854775809",
            "schema.sequences[0].start",
        ),
        (
            "\"precision\": 12",
            "\"precision\": -1",
            "schema.tables[0].columns[3].type.numeric.precision",
        ),
        (
            "\"precision\": 12",
            "\"precision\": 4294967296",
            "schema.tables[0].columns[3].type.numeric.precision",
        ),
        (
            "\"schemas\": [\n      \"billing\"\n    ]",
            "\"schemas\": \"billing\"",
            "schema.schemas",
        ),
        (
            "\"tables\": [",
            "\"tables\": null, \"x\": [",
            "schema.tables",
        ),
        (
            "\"sql\": \"now()\"",
            "\"sql\": [\"now()\"]",
            "schema.tables[0].columns[5].default.sql",
        ),
        (
            "\"kind\": \"function\"",
            "\"kind\": \"FUNCTION\"",
            "schema.objects[0].kind",
        ),
        (
            "\"order\": \"desc\"",
            "\"order\": null",
            "schema.tables[0].indexes[0].columns[0].order",
        ),
    ];
    for (from, to, at) in cases {
        let case = reid(&doc.replacen(from, to, 1));
        assert_ne!(case, doc, "{from} did not apply");
        let e = err(&case);
        assert!(matches!(e.kind, K::Malformed(_)), "{to}: {e:?}");
        assert_eq!(path(&e), Some(at), "{to}");
    }
}

#[test]
fn version_is_dispatched_first_and_unknown_versions_are_refused() {
    let doc = json(&rich_model());
    let with = |v: &str| doc.replacen("\"version\": 1,", &format!("\"version\": {v},"), 1);
    for (v, expected) in [
        ("0", 0_u64),
        ("2", 2),
        ("4294967297", 4_294_967_297),
        ("18446744073709551615", u64::MAX),
    ] {
        let e = err(&with(v));
        assert_eq!(e.kind, K::UnsupportedVersion(expected), "{v}");
        assert_eq!(path(&e), Some("version"));
        assert!(e.to_string().contains(&expected.to_string()));
    }
    // read first: a v2 document with a body v1 would reject is still "unsupported version", not a shape or id error
    let v2 = "{\"version\": 2, \"id\": \"not hex\", \"whatever\": {\"new\": [1, 2]}}";
    assert_eq!(err(v2).kind, K::UnsupportedVersion(2));
    let v2_last = "{\"id\": 5, \"stuff\": [], \"version\": 2}";
    assert_eq!(err(v2_last).kind, K::UnsupportedVersion(2));
    for v in [
        "\"1\"",
        "1.0",
        "-1",
        "null",
        "true",
        "[1]",
        "{}",
        "18446744073709551616",
        "1e400",
    ] {
        let e = err(&with(v));
        assert!(matches!(e.kind, K::Malformed(_)), "{v}: {e:?}");
        assert_eq!(path(&e), Some("version"), "{v}");
    }
    let missing = doc.replacen("\"version\": 1,\n", "", 1);
    assert!(matches!(err(&missing).kind, K::Malformed(_)));
}

#[test]
fn edited_content_with_a_stale_id_is_rejected() {
    let doc = json(&rich_model());
    // (edit, canonical after the edit)
    let edits = [
        ("\"total >= 0\"", "\"total >= 1\"", true),
        ("\"total >= 0\"", "\"total  >= 0\"", false), // un-normalized SQL
        ("\"uuid_ops\"", "\"UUID_OPS\"", true),
        ("\"draft\",", "\"Draft\",", true),
        ("\"start\": 1000", "\"start\": 1001", true),
        ("\"cache\": 10", "\"cache\": 11", true),
        (
            "\"prev_id\": null",
            &format!("\"prev_id\": \"{}\"", "0".repeat(64)),
            true,
        ),
    ];
    for (from, to, canonical) in edits {
        let case = doc.replacen(from, to, 1);
        assert_ne!(case, doc, "{from} did not apply");
        // the id is checked first (docs/snapshot.md, "`id` and `prev_id`"): a stale id is BadId
        let e = err(&case);
        assert!(matches!(e.kind, K::BadId(_)), "{to}: {e:?}");
        assert_eq!(path(&e), Some("id"));
        // with the id the format prescribes, a canonical edit is accepted (a hash, not a signature)
        let fixed = Snapshot::from_json(&reid(&case));
        if canonical {
            assert!(fixed.is_ok(), "{to}: {fixed:?}");
        } else {
            let e = fixed.unwrap_err();
            assert!(e.to_string().contains("canonical form"), "{to}: {e}");
        }
    }
    // reordering two tables changes the stored content: rejected
    let mut v: serde_json::Value = serde_json::from_str(&doc).unwrap();
    v["schema"]["tables"].as_array_mut().unwrap().reverse();
    let reordered = serde_json::to_string_pretty(&v).unwrap();
    assert!(matches!(err(&reordered).kind, K::BadId(_)));
}

#[test]
fn a_valid_id_over_a_non_canonical_model_is_rejected() {
    let doc = json(&rich_model());
    let two = Model::new()
        .with_table(Table::new(public("t_a")).column(Column::new("x", SqlType::Integer)))
        .with_table(Table::new(public("t_b")).column(Column::new("x", SqlType::Integer)));
    let unsorted = json(&two)
        .replacen("\"t_a\"", "\"@\"", 1)
        .replacen("\"t_b\"", "\"t_a\"", 1)
        .replacen("\"@\"", "\"t_b\"", 1);
    let one = Model::new()
        .with_table(Table::new(public("t")).column(Column::new("a", SqlType::Integer.array())));
    let nested = json(&one).replacen(
        "\"array\": \"integer\"",
        "\"array\": {\n                \"array\": \"integer\"\n              }",
        1,
    );
    let cases = [
        (
            "un-normalized default",
            doc.replacen("\"sql\": \"now()\"", "\"sql\": \"NOW( )\"", 1),
        ),
        (
            "wrapped check",
            doc.replacen("\"total >= 0\"", "\"(total >= 0)\"", 1),
        ),
        (
            "commented predicate",
            doc.replacen("\"total > 0\"", "\"total > 0 -- x\"", 1),
        ),
        ("unsorted tables", unsorted),
        ("unsorted depends_on", {
            let a = "\"schema\": \"billing\",\n            \"name\": \"invoices\"";
            let b = "\"schema\": \"public\",\n            \"name\": \"customers\"";
            assert!(doc.contains(a) && doc.contains(b), "depends_on layout");
            doc.replacen(a, "@@", 1)
                .replacen(b, a, 1)
                .replacen("@@", b, 1)
        }),
        ("nested array", nested),
        (
            "literal default with spaces",
            doc.replacen("\"sql\": \"'draft'\"", "\"sql\": \" ( 'draft' ) \"", 1),
        ),
        (
            "literal default uppercased",
            doc.replacen("\"sql\": \"0.00\"", "\"sql\": \"(0.00)\"", 1),
        ),
        (
            "lowercase string prefix",
            doc.replacen("\"sql\": \"'draft'\"", "\"sql\": \"e'draft'\"", 1),
        ),
    ];
    for (what, case) in cases {
        assert!(!case.contains('@') && case != doc, "{what} did not apply");
        let case = reid(&case);
        let e = Snapshot::from_json(&case)
            .err()
            .unwrap_or_else(|| panic!("{what}: accepted with a valid id"));
        assert!(e.to_string().contains("canonical form"), "{what}: {e}");
    }
    // the reader maps method names case-insensitively, so the file is not compared with what to_json writes
    let gin = reid(&doc.replacen("\"method\": \"gin\"", "\"method\": \"GIN\"", 1));
    assert_ne!(gin, reid(&doc));
    let r = Snapshot::from_json(&gin);
    known_failure("snapshot.uppercase_index_method_accepted", || {
        assert!(r.is_err(), "\"method\": \"GIN\" accepted with a valid id");
    });
}

#[test]
fn forged_and_malformed_ids_are_rejected() {
    let doc = json(&rich_model());
    let id = id_of(&doc).to_owned();
    let flip = format!("{}{}", &id[..63], if id.ends_with('0') { '1' } else { '0' });
    for bad in [
        flip,
        "0".repeat(64),
        id.to_uppercase(),
        format!("{id} "),
        id[..63].to_owned(),
        format!("{id}0"),
        String::new(),
    ] {
        let e = err(&doc.replacen(&id, &bad, 1));
        assert!(matches!(e.kind, K::BadId(_)), "{bad}: {e:?}");
        assert_eq!(path(&e), Some("id"));
    }
    for bad in ["5", "null"] {
        let e = err(&doc.replacen(&format!("\"{id}\""), bad, 1));
        assert!(matches!(e.kind, K::Malformed(_) | K::BadId(_)), "{bad}");
        assert_eq!(path(&e), Some("id"));
    }
    // prev_id: wrong shape, or pointing at itself (a cycle of one)
    for bad in ["\"abc\"", &format!("\"{}\"", "A".repeat(64))] {
        let e = err(&reid(&doc.replacen(
            "\"prev_id\": null",
            &format!("\"prev_id\": {bad}"),
            1,
        )));
        assert!(matches!(e.kind, K::BadId(_)), "{bad}");
        assert_eq!(path(&e), Some("prev_id"));
    }
    let selfref = doc.replacen("\"prev_id\": null", &format!("\"prev_id\": \"{id}\""), 1);
    assert!(matches!(err(&selfref).kind, K::BadId(_)));
}

#[test]
fn crlf_and_a_leading_bom_are_accepted() {
    let s = snap(&rich_model());
    let doc = s.to_json().unwrap();
    // git with autocrlf on Windows, and editors that write a BOM
    assert_eq!(Snapshot::from_json(&doc.replace('\n', "\r\n")).unwrap(), s);
    assert_eq!(Snapshot::from_json(&format!("\u{FEFF}{doc}")).unwrap(), s);
    assert_eq!(
        Snapshot::from_json(&format!("\u{FEFF}{}", doc.replace('\n', "\r\n"))).unwrap(),
        s
    );
    let root = temp_dir("bom");
    let file = root.join(SNAPSHOT_FILE_NAME);
    std::fs::write(&file, format!("\u{FEFF}{}", doc.replace('\n', "\r\n"))).unwrap();
    assert_eq!(Snapshot::read(&file).unwrap(), s);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_file_not_in_canonical_form_is_rejected_even_with_a_valid_id() {
    let s = snap(&rich_model());
    let doc = s.to_json().unwrap();
    let v: serde_json::Value = serde_json::from_str(&doc).unwrap();
    let cases = [
        ("minified", compact(&doc)),
        // serde_json::Value sorts keys: same content, same (valid) id, other key order
        (
            "keys reordered",
            format!("{}\n", serde_json::to_string_pretty(&v).unwrap()),
        ),
        ("four-space indent", doc.replace("\n  ", "\n    ")),
        ("no trailing newline", doc.trim_end().to_owned()),
        ("trailing space", doc.replacen(",\n", ", \n", 1)),
        (
            "space before colon",
            doc.replacen("\"version\": 1", "\"version\" : 1", 1),
        ),
        ("BOM in the middle", doc.replacen('\n', "\n\u{FEFF}", 1)),
        ("two BOMs", format!("\u{FEFF}\u{FEFF}{doc}")),
        (
            "unicode escape",
            doc.replacen("\"billing\"", "\"bill\\u0069ng\"", 1),
        ),
        ("tab indent", doc.replacen("\n  \"id\"", "\n\t\"id\"", 1)),
        ("lone CR line ends", doc.replace('\n', "\r")),
    ];
    for (what, case) in cases {
        assert_ne!(case, doc, "{what} did not apply");
        let e = Snapshot::from_json(&case)
            .err()
            .unwrap_or_else(|| panic!("{what}: accepted"));
        // a stray BOM is not JSON at all; every other case is valid JSON with a valid id
        if !matches!(what, "BOM in the middle" | "two BOMs") {
            assert!(e.to_string().contains("canonical form"), "{what}: {e}");
        }
    }
    // "byte-for-byte what to_json writes": exactly one trailing newline
    let extra = Snapshot::from_json(&format!("{doc}\n"));
    known_failure("snapshot.extra_trailing_newline_accepted", || {
        assert!(extra.is_err(), "two trailing newlines accepted");
    });
    // an omitted-by-default key written explicitly: same content and id, not canonical
    let explicit = doc.replacen(
        "\"name\": \"customers\",",
        "\"name\": \"customers\",\n        \"rls_enabled\": false,",
        1,
    );
    assert_ne!(explicit, doc);
    assert!(
        err(&explicit).to_string().contains("canonical form"),
        "explicit false"
    );
}

#[test]
fn deep_nesting_is_an_error_not_a_stack_overflow() {
    for depth in [200, 100_000] {
        let unknown = format!(
            "{{\"version\": 1, \"x\": {}{}}}",
            "[".repeat(depth),
            "]".repeat(depth)
        );
        assert!(Snapshot::from_json(&unknown).is_err());
        let peek = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        assert!(Snapshot::from_json(&peek).is_err());
        let ty = format!(
            "{}\"integer\"{}",
            "{\"array\": ".repeat(depth),
            "}".repeat(depth)
        );
        let doc = json(&rich_model()).replacen("\"type\": \"uuid\"", &format!("\"type\": {ty}"), 1);
        assert!(Snapshot::from_json(&reid(&doc)).is_err());
    }
}

#[test]
fn large_documents_are_read_in_reasonable_time() {
    let mut model = Model::new();
    for t in 0..2000 {
        let mut table = Table::new(public(&format!("t{t:04}")));
        for c in 0..12 {
            table = table.column(
                Column::new(format!("c{c}"), SqlType::Varchar(Some(64))).default_sql("'x'"),
            );
        }
        table = table
            .index(Index::new(
                format!("t{t:04}_idx"),
                [IndexColumn::column("c1")],
            ))
            .check(Check::new(format!("t{t:04}_check"), "c1 <> c2"));
        model = model.with_table(table);
    }
    // and one 4 MiB string
    model.tables[0].checks[0].expression = format!("c1 <> '{}'", "é".repeat(2 << 20));
    let started = Instant::now();
    let s = snap(&model);
    let doc = s.to_json().unwrap();
    assert!(doc.len() > 4 << 20, "{}", doc.len());
    let back = Snapshot::from_json(&doc).unwrap();
    assert_eq!(back, s);
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn hostile_strings_round_trip_exactly() {
    let nasty = [
        "",
        " ",
        "\u{0}",
        "\u{FEFF}",
        "\"",
        "\\",
        "\u{202E}gnp.exe",
        "e\u{301}",
        "😀",
        "a\nb",
        "\u{7f}",
        "__proto__",
        "constructor",
    ];
    for (i, s) in nasty.iter().enumerate() {
        let m = Model::new()
            .with_enum(Enum::new(public(s), [*s, "x"]))
            .with_table(
                Table::new(ObjectName::new(*s, format!("t{s}")))
                    .column(Column::new(*s, SqlType::Custom((*s).to_owned()))),
            )
            .with_object(SqlObject::new(public("o"), SqlObjectKind::Other, *s));
        let snap = snap(&m);
        let back = Snapshot::from_json(&snap.to_json().unwrap()).unwrap();
        assert_eq!(back, snap, "case {i}");
    }
}

// ---- property: seeded random models ----------------------------------------------------------------------------

const SQL_POOL: &[&str] = &[
    "now()",
    "NOW( )",
    "(a >= 0)",
    "((a>=0 AND b<>'x  Y'))",
    "lower(\"name\") -- c\n",
    "status IN ('a','B')",
    "x::TEXT[]",
    "/* a /* b */ c */ 1",
    "$$ keep  THIS $$",
    "E'it\\'s'",
    "'{}'::jsonb",
    "coalesce(a, 0) + 1.5E3",
    "\"Mixed Case\" IS NOT NULL",
    "array[1, 2]",
    "'é 😀 שלום'",
    "-1",
];

fn random_name(rng: &mut Rng, prefix: &str) -> String {
    let tails = ["", "_x", "É", "😀", " sp", "\"q", "9"];
    format!("{prefix}{}{}", rng.below(50), rng.pick(&tails))
}

fn random_type(rng: &mut Rng, enums: &[ObjectName], depth: usize) -> SqlType {
    let p = |rng: &mut Rng| {
        if rng.chance(50) {
            Some(rng.below(7) as u32)
        } else {
            None
        }
    };
    match rng.below(if depth < 3 { 24 } else { 23 }) {
        0 => SqlType::SmallInt,
        1 => SqlType::Integer,
        2 => SqlType::BigInt,
        3 => SqlType::Numeric {
            precision: p(rng),
            scale: if rng.chance(50) {
                Some(rng.below(9) as i32 - 4)
            } else {
                None
            },
        },
        4 => SqlType::Real,
        5 => SqlType::DoublePrecision,
        6 => SqlType::Boolean,
        7 => SqlType::Text,
        8 => SqlType::Varchar(p(rng)),
        9 => SqlType::Char(p(rng)),
        10 => SqlType::Uuid,
        11 => SqlType::Date,
        12 => SqlType::Time {
            precision: p(rng),
            with_time_zone: rng.chance(50),
        },
        13 => SqlType::Timestamp {
            precision: p(rng),
            with_time_zone: rng.chance(50),
        },
        14 => SqlType::Interval { precision: p(rng) },
        15 => SqlType::Bytea,
        16 => SqlType::Json,
        17 => SqlType::Jsonb,
        18 => SqlType::Inet,
        19 => SqlType::Cidr,
        20 if !enums.is_empty() => SqlType::Enum(rng.pick(enums).clone()),
        21 => SqlType::Custom(random_name(rng, "ty")),
        22 if depth < 3 => random_type(rng, enums, depth + 1).array(),
        _ => SqlType::Text,
    }
}

fn random_model(rng: &mut Rng) -> Model {
    let mut m = Model::new();
    for _ in 0..rng.below(4) {
        m = m.with_schema(random_name(rng, "s"));
    }
    let mut enums = Vec::new();
    for _ in 0..rng.below(4) {
        let name = ObjectName::new(
            random_name(rng, "s"),
            format!("e{}_{}", enums.len(), random_name(rng, "")),
        );
        let labels: Vec<String> = (0..1 + rng.below(4))
            .map(|_| random_name(rng, "L"))
            .collect();
        m = m.with_enum(Enum::new(name.clone(), labels));
        enums.push(name);
    }
    let extremes = [0, 1, -1, i64::MIN, i64::MAX];
    for i in 0..rng.below(3) {
        let mut s = Sequence::new(ObjectName::new(
            "public",
            format!("seq{i}_{}", random_name(rng, "")),
        ));
        if rng.chance(50) {
            s = s.start(*rng.pick(&extremes));
        }
        if rng.chance(50) {
            s = s
                .increment(*rng.pick(&extremes))
                .max_value(*rng.pick(&extremes));
        }
        if rng.chance(30) {
            s = s
                .min_value(*rng.pick(&extremes))
                .cache(*rng.pick(&extremes))
                .cycle();
        }
        m = m.with_sequence(s);
    }
    let mut tables = Vec::new();
    for _ in 0..rng.below(6) {
        let name = ObjectName::new(
            random_name(rng, "s"),
            format!("t{}_{}", tables.len(), random_name(rng, "")),
        );
        let mut t = Table::new(name.clone());
        let ncols = 1 + rng.below(6);
        let cols: Vec<String> = (0..ncols)
            .map(|i| format!("c{i}{}", rng.pick(&["", "É", " x"])))
            .collect();
        for c in &cols {
            let mut col = Column::new(c.clone(), random_type(rng, &enums, 0));
            if rng.chance(40) {
                col = col.not_null();
            }
            match rng.below(6) {
                0 => col = col.default_sql(*rng.pick(SQL_POOL)),
                1 => col = col.default_literal(rng.next() as i64),
                2 => col = col.default_literal(rng.chance(50)),
                3 => col = col.default_literal(random_name(rng, "it's \\ ")),
                4 => col = col.generated_always_as(*rng.pick(SQL_POOL)),
                _ => {}
            }
            if rng.chance(10) {
                col = col.identity(if rng.chance(50) {
                    IdentityKind::Always
                } else {
                    IdentityKind::ByDefault
                });
            }
            t = t.column(col);
        }
        let some_cols = |rng: &mut Rng| -> Vec<String> {
            let mut c = cols.clone();
            shuffle(&mut c, rng);
            c.truncate(1 + rng.below(cols.len()));
            c
        };
        if rng.chance(60) {
            t = t.primary_key(PrimaryKey::new(some_cols(rng)));
        }
        for _ in 0..rng.below(3) {
            let mut u = Unique::new(some_cols(rng));
            if rng.chance(30) {
                u = u.nulls_not_distinct();
            }
            t = t.unique(u);
        }
        for i in 0..rng.below(4) {
            let mut keys = Vec::new();
            for c in some_cols(rng) {
                let mut k = if rng.chance(30) {
                    IndexColumn::expression(*rng.pick(SQL_POOL))
                } else {
                    IndexColumn::column(c)
                };
                if rng.chance(30) {
                    k = k.desc();
                }
                if rng.chance(30) {
                    k = k.nulls(if rng.chance(50) {
                        NullsOrder::First
                    } else {
                        NullsOrder::Last
                    });
                }
                if rng.chance(20) {
                    k = k.opclass("text_pattern_ops");
                }
                keys.push(k);
            }
            let mut ix = Index::new(format!("ix{i}_{}", random_name(rng, "")), keys).method(
                rng.pick(&[
                    IndexMethod::Btree,
                    IndexMethod::Gin,
                    IndexMethod::Brin,
                    IndexMethod::Other("rum".into()),
                ])
                .clone(),
            );
            if rng.chance(30) {
                ix = ix.unique();
            }
            if rng.chance(30) {
                ix = ix.where_clause(*rng.pick(SQL_POOL));
            }
            if rng.chance(30) {
                ix = ix.include(some_cols(rng));
            }
            t = t.index(ix);
        }
        for i in 0..rng.below(3) {
            t = t.check(Check::new(
                format!("ck{i}{}", random_name(rng, "")),
                *rng.pick(SQL_POOL),
            ));
        }
        if let Some(target) = tables.last().cloned().filter(|_| rng.chance(50)) {
            let action = *rng.pick(&[
                ReferentialAction::NoAction,
                ReferentialAction::Restrict,
                ReferentialAction::Cascade,
                ReferentialAction::SetNull,
                ReferentialAction::SetDefault,
            ]);
            let mut fk = ForeignKey::new(some_cols(rng), target, ["id"])
                .on_delete(action)
                .on_update(action);
            if rng.chance(30) {
                fk = fk.deferrable(Deferral::InitiallyImmediate);
            }
            t = t.foreign_key(fk);
        }
        if rng.chance(30) {
            t = t.row_level_security();
        }
        tables.push(name);
        m = m.with_table(t);
    }
    for i in 0..rng.below(3) {
        let mut o = SqlObject::new(
            public(&format!("o{i}")),
            *rng.pick(&[
                SqlObjectKind::Function,
                SqlObjectKind::Trigger,
                SqlObjectKind::Policy,
                SqlObjectKind::Grant,
                SqlObjectKind::View,
                SqlObjectKind::Extension,
                SqlObjectKind::Other,
            ]),
            "CREATE  something;",
        );
        if rng.chance(50) {
            o = o.drop_sql("DROP something");
        }
        o = o.depends_on(tables.iter().filter(|_| rng.chance(50)).cloned());
        m = m.with_object(o);
    }
    m
}

#[test]
fn random_models_round_trip_and_reach_a_fixed_point() {
    for seed in 1..=400_u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let model = random_model(&mut rng);
        let prev = rng.chance(50).then(|| format!("{:064x}", u128::from(seed)));
        let s = Snapshot::new(&model, prev.clone()).unwrap();
        let doc = s.to_json().unwrap();
        let back = Snapshot::from_json(&doc).unwrap();
        assert_eq!(back, s, "seed {seed}");
        let again = Snapshot::new(&back.model, prev.clone()).unwrap();
        assert_eq!(
            again.to_json().unwrap(),
            doc,
            "seed {seed}: not a fixed point"
        );
        // declaration order never leaks
        let scrambled = scramble(&model, &mut rng);
        assert_eq!(
            Snapshot::new(&scrambled, prev).unwrap().to_json().unwrap(),
            doc,
            "seed {seed}: order leaked"
        );
    }
}

#[test]
fn reading_writes_nothing_and_paths_are_not_stored() {
    let root = temp_dir("nopaths");
    let file = root.join(SNAPSHOT_FILE_NAME);
    let s = snap(&rich_model());
    s.write(&file).unwrap();
    let before = std::fs::read(&file).unwrap();
    let _ = Snapshot::read(&file).unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), before);
    assert!(
        !String::from_utf8(before)
            .unwrap()
            .contains(&*root.to_string_lossy())
    );
    let _ = std::fs::remove_dir_all(Path::new(&root));
}
