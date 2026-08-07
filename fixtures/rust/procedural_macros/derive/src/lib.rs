//! Trivial `#[derive(Answer)]` macro.
//!
//! Written by hand against `proc_macro` only (no `syn`/`quote`) so this
//! fixture pulls in no external crates and keeps `Cargo.lock` tiny.
//! Expands `struct Name ...` / `enum Name ...` into
//! `impl Answer for Name { fn answer() -> u32 { 42 } }`. The `Answer` trait
//! itself lives in the using crate; expansion happens in that crate's scope,
//! so the unqualified `Answer` in the generated code resolves there.

use proc_macro::{TokenStream, TokenTree};

#[proc_macro_derive(Answer)]
pub fn derive_answer(input: TokenStream) -> TokenStream {
    let mut tokens = input.into_iter();
    let mut name = String::new();
    while let Some(tt) = tokens.next() {
        if let TokenTree::Ident(ident) = &tt {
            let text = ident.to_string();
            if text == "struct" || text == "enum" {
                if let Some(TokenTree::Ident(name_ident)) = tokens.next() {
                    name = name_ident.to_string();
                }
                break;
            }
        }
    }
    format!("impl Answer for {name} {{ fn answer() -> u32 {{ 42 }} }}")
        .parse()
        .expect("generated impl must parse")
}
