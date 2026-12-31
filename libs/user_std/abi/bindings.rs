use quote::quote;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use syn::{Ident, Item, ReturnType, Type, parse_file};

pub fn generate(source: &Path, host: bool) -> PathBuf {
    let mut functions = Vec::new();
    for name in [
        "heap.rs",
        "filesystem.rs",
        "file.rs",
        "exception.rs",
        "object.rs",
        "service.rs",
        "session.rs",
    ] {
        let file = source.join(name);
        println!("cargo::rerun-if-changed={}", file.display());
        let module = parse_file(&fs::read_to_string(file).unwrap()).unwrap();
        for item in module.items {
            let Item::Fn(function) = item else { continue };
            if !function.attrs.iter().any(|attr| {
                attr.path().is_ident("unsafe")
                    && attr.parse_args::<Ident>().is_ok_and(|id| id == "no_mangle")
            }) {
                continue;
            }
            let mut sig = function.sig;
            assert!(
                sig.abi
                    .as_ref()
                    .and_then(|abi| abi.name.as_ref())
                    .is_some_and(|name| name.value() == "C")
            );
            if host {
                let body = match &sig.output {
                    ReturnType::Default => quote!(),
                    ReturnType::Type(_, ty) if matches!(**ty, Type::Ptr(_)) => quote!(null_mut()),
                    ReturnType::Type(_, _) => quote!(UNSUPPORTED),
                };
                functions.push(quote!(#[allow(unused_variables)] pub #sig { #body }));
            } else {
                sig.abi = None;
                sig.unsafety = None;
                functions.push(quote!(pub #sig;));
            }
        }
    }
    let bindings = if host {
        quote!(#(#functions)*)
    } else {
        quote! {
            #[cfg_attr(target_os = "windows", link(name = "user_std", kind = "raw-dylib"))]
            #[cfg_attr(not(target_os = "windows"), link(name = "user_std"))]
            unsafe extern "C" { #(#functions)* }
        }
    };
    let path = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("imports.rs");
    fs::write(&path, bindings.to_string()).unwrap();
    path
}
