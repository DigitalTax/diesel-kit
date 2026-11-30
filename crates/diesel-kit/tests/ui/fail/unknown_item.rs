fn main() {
    let _ = diesel_kit::schema! {
        view v { create = "SELECT 1" }
    };
}
