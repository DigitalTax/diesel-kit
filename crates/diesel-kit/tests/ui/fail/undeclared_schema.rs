fn main() {
    let _ = diesel_kit::schema! {
        enum ghost.e { "a" }
        sequence ghost.s {}
        table ghost.t { id: integer() }
        raw ghost.r { create = "SELECT 1" }
    };
}
