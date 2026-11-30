fn main() {
    let _ = diesel_kit::schema! {
        schema s;
        schema s;
        type text = "citext";
        type money = "numeric";
        type money = "numeric(18, 2)";
        enum uuid { "a" }
        enum thing { "a" }
        table thing { id: integer() }
        sequence thing {}
        table t { a: money(1), b: thing(2) }
    };
}
