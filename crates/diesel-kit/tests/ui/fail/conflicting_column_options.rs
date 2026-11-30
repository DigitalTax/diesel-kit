fn main() {
    let _ = diesel_kit::schema! {
        table t {
            a: integer().default(1).default_sql("2"),
            b: integer().identity_always().generated_always_as("1"),
            c: integer().default(1).default(2),
        }
    };
}
