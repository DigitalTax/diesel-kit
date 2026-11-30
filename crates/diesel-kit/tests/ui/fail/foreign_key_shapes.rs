fn main() {
    let _ = diesel_kit::schema! {
        table p { a: integer(), b: integer(), unique([a, b]) }
        table t {
            a: integer().references(p),
            b: integer().references(p.a).on_delete(explode),
            x: integer(),
            y: integer(),
            foreign_key([x, y]).references(p, [a]),
            foreign_key([x]),
            foreign_key([y]).on_delete(cascade),
            foreign_key([x]).references(p, [a]).references(p, [a]).frobnicate(),
            foreign_key([x]).references("p", [a]),
        }
    };
}
