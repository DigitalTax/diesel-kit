fn main() {
    let _ = diesel_kit::schema! {
        #[foo]
        table a { id: integer() }
        #[renamed_from(old)]
        table b { id: integer() }
        #[row_level_security]
        enum e { "x" }
    };
}
