fn main() {
    let _ = diesel_kit::schema! {
        columns a { x: integer(), ..b }
        columns b { y: integer() }
        columns a { z: integer() }
        table t { ..a, ..nope }
    };
}
