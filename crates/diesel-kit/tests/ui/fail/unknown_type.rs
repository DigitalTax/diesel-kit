fn main() {
    let _ = diesel_kit::schema! {
        table t { a: txt(), b: billing.status() }
    };
}
