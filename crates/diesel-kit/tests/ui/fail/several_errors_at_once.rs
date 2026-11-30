// One invocation with mistakes in different items: every one is reported, each at its own token.
fn main() {
    let _ = diesel_kit::schema! {
        table a { id: integr(), id: text() }
        table b { x: integer().references(a.nope), unique([ghost]) }
        enum ghost.e { "x" }
        raw r { kind = nope, create = "x" }
    };
}
