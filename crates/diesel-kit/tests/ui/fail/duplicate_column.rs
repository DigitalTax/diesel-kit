fn main() {
    let _ = diesel_kit::schema! {
        columns stamps { created_at: timestamptz() }
        table t { id: integer(), id: text(), created_at: date(), ..stamps }
    };
}
