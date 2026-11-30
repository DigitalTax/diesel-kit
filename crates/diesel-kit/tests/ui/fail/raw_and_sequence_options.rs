fn main() {
    let _ = diesel_kit::schema! {
        raw no_create { kind = function }
        raw bad_kind { kind = table, create = "x" }
        raw bad_opt { create = "x", owner = "me" }
        raw bad_value { create = 1, depends_on = [1, "x", a.b.c] }
        sequence q { start, cycle = true, step = 2, cache = "10" }
    };
}
