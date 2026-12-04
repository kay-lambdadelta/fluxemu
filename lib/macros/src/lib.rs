use data_encoding::HEXLOWER_PERMISSIVE;
use proc_macro::TokenStream;
use quote::quote;
use syn::{LitStr, parse_macro_input};

const ROM_ID_LENGTH: usize = 32;

#[proc_macro]
pub fn rom_id(input: TokenStream) -> TokenStream {
    let literal = parse_macro_input!(input as LitStr);

    match parse_rom_id(&literal) {
        Ok(bytes) => quote! { ::fluxemu_program::RomId([#(#bytes),*]) }.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

fn parse_rom_id(literal: &LitStr) -> Result<[u8; ROM_ID_LENGTH], syn::Error> {
    let digits = literal.value();

    if digits.len() != ROM_ID_LENGTH * 2 {
        return Err(syn::Error::new(
            literal.span(),
            format!(
                "ROM id must be {} hex digits, got {}",
                ROM_ID_LENGTH * 2,
                digits.len()
            ),
        ));
    }

    let bytes = HEXLOWER_PERMISSIVE
        .decode(digits.as_bytes())
        .map_err(|error| {
            syn::Error::new(
                literal.span(),
                format!("invalid hexadecimal literal: {error}"),
            )
        })?;

    bytes
        .try_into()
        .map_err(|_| syn::Error::new(literal.span(), "decoded ROM id has the wrong length"))
}
