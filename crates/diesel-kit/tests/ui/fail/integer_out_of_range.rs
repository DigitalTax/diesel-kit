fn main() {
    let _ = diesel_kit::schema! {
        sequence q { max_value = 9223372036854775808 }
    };
}
