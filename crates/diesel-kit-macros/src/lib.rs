//! Procedural macros for diesel-kit. Use the `diesel-kit` crate instead of depending on this one; the DSL is
//! documented there.

mod expand;
mod parse;

use proc_macro::TokenStream;
use quote::quote;

/// Defines a PostgreSQL schema and expands to a `diesel_kit::Model`. See the `diesel-kit` crate documentation.
#[proc_macro]
pub fn schema(input: TokenStream) -> TokenStream {
    let result = syn::parse::<parse::Input>(input).and_then(|parsed| expand::expand(&parsed));
    match result {
        Ok(tokens) => tokens.into(),
        // An expression that still has the right type, so the errors are not followed by unrelated ones.
        Err(e) => {
            let errors = e.to_compile_error();
            quote! {{ #errors ::diesel_kit::model::Model::new() }}.into()
        }
    }
}
