fn main() {
    let _ = diesel_kit::schema! {
        table t {
            a: integer(),
            primary_key([zz]),
            unique([a, yy]),
            foreign_key([xx]).references(t, [a]),
            index("t_i", [ww, sql("lower(a)"), "vv"]).include([uu]),
        }
    };
}
