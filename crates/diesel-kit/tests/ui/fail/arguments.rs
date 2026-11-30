fn main() {
    let _ = diesel_kit::schema! {
        table t {
            a: integer,
            b: varchar(1, 2),
            c: text().not_null(true),
            d: varchar(-1),
            e: numeric(4294967296),
            f: text().default([1]),
            h: text().default_sql(now),
            check(1, "a > 0"),
            index(i, [a]),
            unique(a),
        }
    };
}
