fn main() {
    let _ = diesel_kit::schema! {
        columns inner { x: integer() }
        columns outer { y: integer(), ..inner }
        table t { ..outer }
    };
}
