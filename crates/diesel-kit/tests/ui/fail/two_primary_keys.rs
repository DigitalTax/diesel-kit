fn main() {
    let _ = diesel_kit::schema! {
        table t {
            a: integer().primary_key(),
            b: integer().primary_key(),
            primary_key([a, b]),
        }
    };
}
