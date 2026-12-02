// A string names what an identifier cannot: schemas, types, tables, columns and index columns with spaces or capitals.
fn main() {
    let model = diesel_kit::schema! {
        schema "Odd Schema";

        enum "Odd Schema"."Odd Enum" { "a", "b" }

        table "Odd Schema"."Odd Table" {
            "Odd Column": integer().not_null(),
            kind: "Odd Schema"."Odd Enum"().array(),
            primary_key(["Odd Column"]),
            index("odd_idx", ["Odd Column".desc().nulls_last(), kind]),
        }

        table child {
            parent: integer().not_null(),
            foreign_key([parent]).references("Odd Schema"."Odd Table", ["Odd Column"]),
        }

        raw "Odd Schema"."a.b" {
            kind = other,
            create = "SELECT 1",
            depends_on = ["Odd Schema"."Odd Table", public."x y"],
        }
        table "x y" { id: integer().primary_key() }
    };
    assert!(model.validate().is_ok(), "{:?}", model.validate());
}
