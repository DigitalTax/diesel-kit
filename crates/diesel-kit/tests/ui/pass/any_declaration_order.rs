// Foreign keys, enums, type aliases and column groups can be used before they are declared.
fn main() {
    let model = diesel_kit::schema! {
        table invoices {
            id: integer().primary_key(),
            customer_id: integer().references(customers.id),
            status: status().not_null(),
            amount: money(),
            ..stamps,
        }
        table customers { id: integer().primary_key() }
        enum status { "a" }
        type money = "numeric(18, 2)";
        columns stamps { created_at: timestamptz() }
    };
    assert!(model.validate().is_ok());
}
