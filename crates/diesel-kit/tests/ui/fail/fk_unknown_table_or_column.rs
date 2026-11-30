fn main() {
    let _ = diesel_kit::schema! {
        table p { id: integer().primary_key() }
        table t {
            a: integer().references(p.nope),
            b: integer().references(gone.id),
            c: integer().references(billing.p.id),
            foreign_key([a]).references(p, [missing]),
        }
    };
}
