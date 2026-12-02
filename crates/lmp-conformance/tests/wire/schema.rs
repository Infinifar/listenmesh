use std::collections::BTreeMap;

use lmp_core::codec::MAX_MESSAGE_SIZE;
use lmp_core::message::{Extension, PROTOCOL_VERSION};
use quote::ToTokens as _;
use ring::digest::{SHA256, digest};
use serde_json::{Value, json};
use syn::punctuated::Punctuated;
use syn::{Attribute, Expr, Fields, GenericArgument, Item, Lit, PathArguments, Token, Type};

pub(super) fn layout() -> Value {
    let messages = syn::parse_file(include_str!("../../../lmp-core/src/message.rs")).unwrap();
    let time = syn::parse_file(include_str!("../../../lmp-core/src/time.rs")).unwrap();
    let mut types = BTreeMap::new();
    for source in [&messages, &time] {
        for item in &source.items {
            match item {
                Item::Struct(record) if wire_type(&record.attrs) => {
                    types.insert(record.ident.to_string(), fields(&record.fields));
                }
                Item::Enum(variant) if wire_type(&variant.attrs) => {
                    let variants: Vec<_> = variant
                        .variants
                        .iter()
                        .map(|variant| {
                            assert_serde_layout(&variant.attrs);
                            assert!(variant.discriminant.is_none());
                            json!([variant.ident.to_string(), fields(&variant.fields)])
                        })
                        .collect();
                    types.insert(variant.ident.to_string(), json!({"variants": variants}));
                }
                _ => {}
            }
        }
    }
    json!({
        "wire_version": PROTOCOL_VERSION,
        "max_envelope_bytes": MAX_MESSAGE_SIZE,
        "max_extension_name_bytes": Extension::MAX_NAME_LEN,
        "reference_validation_sha256": reference_validation(&messages),
        "envelope": "Envelope",
        "directions": {"client": "ClientMessage", "server": "ServerMessage"},
        "types": types,
    })
}

fn reference_validation(messages: &syn::File) -> String {
    // Include canonical encode/decode and extension-name rules. Token streams
    // of the bodies exclude ordinary comments, formatting and unit tests.
    let canonical = syn::parse_file(include_str!("../../../lmp-core/src/codec.rs")).unwrap();
    let mut rules = Vec::new();
    for item in canonical.items {
        match item {
            Item::Fn(function) => {
                rules.push(function.sig.to_token_stream().to_string());
                rules.push(function.block.to_token_stream().to_string());
            }
            Item::Impl(implementation) => {
                rules.push(implementation.self_ty.to_token_stream().to_string());
                for member in implementation.items {
                    if let syn::ImplItem::Fn(method) = member {
                        rules.push(method.sig.to_token_stream().to_string());
                        rules.push(method.block.to_token_stream().to_string());
                    }
                }
            }
            _ => {}
        }
    }
    let validation = messages.items.iter().find_map(|item| {
        let Item::Impl(implementation) = item else { return None };
        if !matches!(implementation.self_ty.as_ref(), Type::Path(path) if path.path.is_ident("Extension")) {
            return None;
        }
        implementation.items.iter().find_map(|member| match member {
            syn::ImplItem::Fn(method) if method.sig.ident == "is_valid_name" => Some(&method.block),
            _ => None,
        })
    }).expect("Extension::is_valid_name is part of the wire contract");
    rules.push(validation.to_token_stream().to_string());
    super::to_hex(digest(&SHA256, rules.join("\n").as_bytes()).as_ref())
}

fn wire_type(attributes: &[Attribute]) -> bool {
    let wire = attributes.iter().any(|attribute| {
        attribute.path().is_ident("derive")
            && attribute
                .parse_args_with(Punctuated::<syn::Path, Token![,]>::parse_terminated)
                .unwrap()
                .iter()
                .any(|path| {
                    path.segments
                        .last()
                        .is_some_and(|part| part.ident == "Serialize")
                })
    });
    if wire {
        assert_serde_layout(attributes);
    }
    wire
}

fn assert_serde_layout(attributes: &[Attribute]) {
    for attr in attributes
        .iter()
        .filter(|attr| attr.path().is_ident("serde"))
    {
        assert_eq!(
            attr.parse_args::<syn::Ident>().unwrap(),
            "transparent",
            "describe any new serde layout attributes in the schema generator"
        );
    }
}

fn fields(fields: &Fields) -> Value {
    for field in fields {
        assert_serde_layout(&field.attrs);
    }
    match fields {
        Fields::Unit => Value::Null,
        Fields::Unnamed(unnamed) if unnamed.unnamed.len() == 1 => type_ref(&unnamed.unnamed[0].ty),
        Fields::Named(named) => {
            let entries: Vec<_> = named
                .named
                .iter()
                .map(|field| {
                    json!([
                        field.ident.as_ref().unwrap().to_string(),
                        type_ref(&field.ty)
                    ])
                })
                .collect();
            json!({"fields": entries})
        }
        _ => panic!("unsupported wire struct or variant"),
    }
}

fn type_ref(ty: &Type) -> Value {
    match ty {
        Type::Array(array) => {
            let Expr::Lit(length) = &array.len else {
                panic!("wire array length must be an integer literal");
            };
            let Lit::Int(length) = &length.lit else {
                panic!("wire array length must be an integer literal");
            };
            json!({"array": [type_ref(&array.elem), length.base10_parse::<usize>().unwrap()]})
        }
        Type::Path(path) if path.qself.is_none() => {
            let part = path.path.segments.last().unwrap();
            let name = part.ident.to_string();
            match &part.arguments {
                PathArguments::None => json!(match name.as_str() {
                    "String" => "string",
                    "B" => "$body",
                    _ => name.as_str(),
                }),
                PathArguments::AngleBracketed(args) if args.args.len() == 1 => {
                    let Some(GenericArgument::Type(inner)) = args.args.first() else {
                        panic!("unsupported wire type argument for {name}");
                    };
                    match name.as_str() {
                        "Option" => json!({"optional": type_ref(inner)}),
                        "Vec" => json!({"sequence": type_ref(inner)}),
                        _ => panic!("unsupported wire container {name}"),
                    }
                }
                _ => panic!("unsupported wire type arguments for {name}"),
            }
        }
        _ => panic!("unsupported wire type"),
    }
}
