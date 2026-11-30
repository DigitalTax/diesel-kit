fn main() {
    let _ = diesel_kit::schema! {
        table t {
            a: integer().nullable(),
            b: integer().not_null().on_delete(cascade),
            c: integer().fk_name("x"),
            exclude([a]),
            check("c1", "a > 0").not_valid(),
            unique([a]).nulls_not_distinct().deferrable(),
            primary_key([a]).nulls_not_distinct(),
            index("i", [a.descending()]).concurrently(),
        }
    };
}
