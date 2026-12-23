// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Expansion of the `#[entity(...)]` attribute.

use crate::{attribute_field_tokens, field_description, telemetry_crate_root};
use proc_macro2::TokenStream;
use quote::quote;
use syn::ext::IdentExt;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{Attribute, Data, DeriveInput, Fields, LitStr, Path, Token, Type};

/// Arguments of `#[entity(type = "...", scope_uid, resource)]`.
pub(crate) struct EntityArgs {
    entity_type: String,
    scope_uid: bool,
    resource: bool,
}

impl syn::parse::Parse for EntityArgs {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let mut entity_type = None;
        let mut scope_uid = false;
        let mut resource = false;

        while !input.is_empty() {
            // `type` is a keyword, so a plain `Ident` parse would reject it.
            let key = input.call(syn::Ident::parse_any)?;
            let name = key.to_string();
            let duplicate = match name.as_str() {
                "type" => {
                    let _ = input.parse::<Token![=]>()?;
                    let value: LitStr = input.parse()?;
                    validate_entity_type(&value)?;
                    entity_type.replace(value.value()).is_some()
                }
                "scope_uid" => std::mem::replace(&mut scope_uid, true),
                "resource" => std::mem::replace(&mut resource, true),
                _ => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!(
                            "unsupported entity argument `{name}`; expected `type`, `scope_uid`, \
                             or `resource`"
                        ),
                    ));
                }
            };
            if duplicate {
                return Err(syn::Error::new(
                    key.span(),
                    format!("duplicate entity argument `{name}`"),
                ));
            }
            if scope_uid && resource {
                return Err(syn::Error::new(
                    key.span(),
                    "`scope_uid` and `resource` cannot be combined: a resource entity is not \
                     projected onto scopes",
                ));
            }
            if input.is_empty() {
                break;
            }
            let _ = input.parse::<Token![,]>()?;
        }

        Ok(Self {
            entity_type: entity_type.ok_or_else(|| {
                syn::Error::new(
                    proc_macro2::Span::call_site(),
                    "missing entity argument `type = \"...\"`",
                )
            })?,
            scope_uid,
            resource,
        })
    }
}

/// Scope attribute keys are `<type>.<field>`, so a type without dots also ensures
/// that keys of different types cannot be equal.
fn validate_entity_type(value: &LitStr) -> syn::Result<()> {
    let name = value.value();
    let valid = name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if valid {
        Ok(())
    } else {
        Err(syn::Error::new(
            value.span(),
            format!(
                "invalid entity type `{name}`; use snake_case: lowercase letters, digits, and \
                 underscores, starting with a letter"
            ),
        ))
    }
}

/// Relationship markers and the `RelationshipType` variant each one stands for.
const RELATIONSHIPS: [(&str, &str); 4] = [
    ("part_of", "PartOf"),
    ("runs_on", "RunsOn"),
    ("member_of", "MemberOf"),
    (CONNECTED_TO, "ConnectedTo"),
];

/// The only relationship that accepts any number of targets.
const CONNECTED_TO: &str = "connected_to";

/// The relationship marker name, if `attr` is one.
fn relationship_marker(attr: &Attribute) -> Option<(&'static str, &'static str)> {
    RELATIONSHIPS
        .into_iter()
        .find(|(marker, _)| attr.path().is_ident(marker))
}

/// Returns the last path segment of a type, e.g. `EntityKey` for
/// `registry::EntityKey`.
fn last_segment(ty: &Type) -> Option<&syn::PathSegment> {
    match ty {
        Type::Path(path) => path.path.segments.last(),
        _ => None,
    }
}

fn is_entity_key(ty: &Type) -> bool {
    last_segment(ty)
        .is_some_and(|segment| segment.ident == "EntityKey" && segment.arguments.is_empty())
}

/// Returns true for `Option<EntityKey>` and `Vec<EntityKey>`.
fn is_entity_key_collection(ty: &Type) -> bool {
    last_segment(ty).is_some_and(|segment| {
        (segment.ident == "Option" || segment.ident == "Vec")
            && matches!(
                &segment.arguments,
                syn::PathArguments::AngleBracketed(args)
                    if args.args.len() == 1
                        && matches!(&args.args[0], syn::GenericArgument::Type(ty) if is_entity_key(ty))
            )
    })
}

/// Expands an entity declaration into the struct, without its relationship
/// markers, and its `Entity` implementation.
pub(crate) fn expand(args: EntityArgs, mut item: DeriveInput) -> syn::Result<TokenStream> {
    let EntityArgs {
        entity_type,
        scope_uid,
        resource,
    } = args;
    if !item.generics.params.is_empty() {
        return Err(syn::Error::new(
            item.generics.span(),
            "entity types cannot be generic",
        ));
    }
    let item_span = item.ident.span();
    let fields = match &mut item.data {
        Data::Struct(data) => match &mut data.fields {
            Fields::Named(named) => &mut named.named,
            _ => {
                return Err(syn::Error::new(
                    item_span,
                    "#[entity] requires a struct with named fields; use `struct Name {}` for an \
                     entity without attributes",
                ));
            }
        },
        _ => {
            return Err(syn::Error::new(
                item_span,
                "#[entity] can only be applied to structs",
            ));
        }
    };

    let root = telemetry_crate_root();
    let mut attributes = Vec::new();
    let mut values = Vec::new();
    let mut relationships = Vec::new();
    let mut single_target_markers = Vec::new();

    for field in fields.iter_mut() {
        let ident = field.ident.clone().expect("named field must have an ident");
        let markers: Vec<Attribute> = field
            .attrs
            .extract_if(.., |attr| relationship_marker(attr).is_some())
            .collect();
        if let Some(second) = markers.get(1) {
            return Err(syn::Error::new(
                second.span(),
                format!("field `{ident}` declares more than one relationship"),
            ));
        }

        if let Some(attr) = markers.first() {
            let (marker, variant) = relationship_marker(attr).expect("extracted as a marker");
            let targets = parse_targets(attr, marker)?;
            if marker != CONNECTED_TO {
                if single_target_markers.contains(&marker) {
                    return Err(syn::Error::new(
                        attr.span(),
                        format!(
                            "duplicate `{marker}` relationship; an entity has at most one \
                             `{marker}` target"
                        ),
                    ));
                }
                single_target_markers.push(marker);
            }
            validate_relationship_field(&field.ty, marker)?;

            let variant = syn::Ident::new(variant, attr.span());
            // `&EntityKey`, `&Option<EntityKey>` and `&Vec<EntityKey>` all iterate
            // over `&EntityKey`, the first one through `from_ref`.
            let keys = if is_entity_key(&field.ty) {
                quote!(::std::slice::from_ref(&self.#ident))
            } else {
                quote!(&self.#ident)
            };
            relationships.push(quote! {
                for target in #keys {
                    relationships.push(#root::entity::Relationship {
                        r#type: #root::entity::RelationshipType::#variant,
                        target: *target,
                        target_types: &[#( <#targets as #root::entity::Entity>::TYPE ),*],
                    });
                }
            });
            continue;
        }

        let key = ident.unraw().to_string();
        if key == "uid" {
            return Err(syn::Error::new(
                ident.span(),
                "`uid` cannot be declared; the registry assigns it",
            ));
        }
        if is_entity_key(&field.ty) || is_entity_key_collection(&field.ty) {
            return Err(syn::Error::new(
                field.ty.span(),
                format!(
                    "field `{ident}` holds an `EntityKey` and needs a relationship: `#[part_of]`, \
                     `#[runs_on]`, `#[member_of]`, or `#[connected_to]`"
                ),
            ));
        }
        if last_segment(&field.ty)
            .is_some_and(|segment| segment.ident == "Option" || segment.ident == "Vec")
        {
            return Err(syn::Error::new(
                field.ty.span(),
                format!(
                    "attribute `{ident}` must have exactly one value, not an `Option` or `Vec`"
                ),
            ));
        }
        let (value_type, value) = attribute_field_tokens(&field.ty, &ident, &root)?;
        let scope_key = format!("{entity_type}.{key}");
        let brief = field_description(field, &ident.unraw());
        attributes.push(quote! {
            #root::entity::EntityAttribute {
                key: #key,
                scope_field: #root::descriptor::AttributeField {
                    key: #scope_key,
                    brief: #brief,
                    r#type: #value_type,
                },
            }
        });
        values.push(value);
    }

    let scope_uid = if scope_uid {
        let key = format!("{entity_type}.uid");
        let brief = format!("Unique id of the {entity_type} entity");
        quote! {
            ::core::option::Option::Some(#root::descriptor::AttributeField {
                key: #key,
                brief: #brief,
                r#type: #root::descriptor::AttributeValueType::String,
            })
        }
    } else {
        quote!(::core::option::Option::None)
    };
    let relationships_body = if relationships.is_empty() {
        quote!(::std::vec::Vec::new())
    } else {
        quote! {
            let mut relationships = ::std::vec::Vec::new();
            #( #relationships )*
            relationships
        }
    };
    let ident = &item.ident;

    Ok(quote! {
        #item

        impl #root::entity::Entity for #ident {
            const DESCRIPTOR: &'static #root::entity::EntityDescriptor =
                &#root::entity::EntityDescriptor {
                    r#type: #entity_type,
                    attributes: &[ #( #attributes ),* ],
                    scope_uid: #scope_uid,
                    resource: #resource,
                };

            fn attribute_values(&self) -> ::std::vec::Vec<#root::attributes::AttributeValue> {
                ::std::vec![ #( #values ),* ]
            }

            fn relationships(&self) -> ::std::vec::Vec<#root::entity::Relationship> {
                #relationships_body
            }
        }
    })
}

/// Parses the target types of a relationship marker and checks how many it lists.
fn parse_targets(attr: &Attribute, marker: &str) -> syn::Result<Vec<Path>> {
    let missing = || {
        syn::Error::new(
            attr.span(),
            format!("`{marker}` requires a target entity type, e.g. `#[{marker}(Node)]`"),
        )
    };
    let syn::Meta::List(list) = &attr.meta else {
        return Err(missing());
    };
    let targets: Vec<Path> = list
        .parse_args_with(Punctuated::<Path, Token![,]>::parse_terminated)?
        .into_iter()
        .collect();
    if targets.is_empty() {
        return Err(missing());
    }
    if marker != CONNECTED_TO && targets.len() > 1 {
        return Err(syn::Error::new(
            attr.span(),
            format!(
                "`{marker}` accepts exactly one target type; only `connected_to` may list several"
            ),
        ));
    }
    Ok(targets)
}

/// Checks that the field type matches the cardinality of its relationship.
fn validate_relationship_field(ty: &Type, marker: &str) -> syn::Result<()> {
    if is_entity_key(ty) || (marker == CONNECTED_TO && is_entity_key_collection(ty)) {
        return Ok(());
    }
    let message = if marker == CONNECTED_TO {
        "a `connected_to` field must be an `EntityKey`, `Option<EntityKey>`, or `Vec<EntityKey>`"
            .to_string()
    } else {
        format!(
            "a `{marker}` field must be a single `EntityKey`; only `connected_to` may hold an \
             `Option` or a `Vec`"
        )
    };
    Err(syn::Error::new(ty.span(), message))
}

// Compile failures are tested by asserting on the generated error, not with
// `trybuild`: CI runs tests from a prebuilt archive in `--offline` mode, where the
// nested cargo build that `trybuild` spawns cannot resolve its dependencies.
#[cfg(test)]
mod tests {
    use super::*;

    fn try_expand(args: &str, item: &str) -> syn::Result<String> {
        let args = syn::parse_str::<EntityArgs>(args)?;
        let item = syn::parse_str::<DeriveInput>(item).expect("the test item should parse");
        expand(args, item).map(|tokens| tokens.to_string())
    }

    fn error(args: &str, item: &str) -> String {
        try_expand(args, item)
            .expect_err("the declaration should be rejected")
            .to_string()
    }

    /// Scenario: a valid entity has an attribute and a relationship.
    /// Guarantees: the struct is emitted without relationship markers, which the
    /// compiler would reject, and with an `Entity` implementation.
    #[test]
    fn emits_struct_without_markers_and_implementation() {
        let out = try_expand(
            r#"type = "port", scope_uid"#,
            "struct Port { id: String, #[part_of(Node)] node: EntityKey }",
        )
        .expect("a valid declaration should expand");

        assert!(out.contains("struct Port { id : String , node : EntityKey }"));
        assert!(out.contains("entity :: Entity for Port"));
        assert!(out.contains(r#"key : "port.id""#));
        assert!(out.contains(r#"key : "port.uid""#));
        assert!(!out.contains("part_of"));
    }

    /// Scenario: the arguments of `#[entity(...)]` are missing, unknown, repeated,
    /// contradictory, or name an invalid type.
    /// Guarantees: each mistake stops compilation with a message that names it.
    #[test]
    fn rejects_invalid_arguments() {
        let cases = [
            ("", "missing entity argument `type = \"...\"`"),
            ("scope_uid", "missing entity argument `type = \"...\"`"),
            (
                r#"type = "node", name = "node""#,
                "unsupported entity argument `name`; expected `type`, `scope_uid`, or `resource`",
            ),
            (
                r#"type = "node", type = "port""#,
                "duplicate entity argument `type`",
            ),
            (
                r#"type = "node", scope_uid, scope_uid"#,
                "duplicate entity argument `scope_uid`",
            ),
            (
                r#"type = "engine", resource, scope_uid"#,
                "`scope_uid` and `resource` cannot be combined: a resource entity is not projected \
                 onto scopes",
            ),
        ];
        for (args, expected) in cases {
            assert_eq!(error(args, "struct Node {}"), expected, "arguments: {args}");
        }
        for name in ["", "Node", "pipeline.instance", "1node", "pipeline-group"] {
            let message = error(&format!("type = {name:?}"), "struct Node {}");
            assert!(
                message.starts_with(&format!("invalid entity type `{name}`; use snake_case")),
                "type {name:?}: {message}"
            );
        }
    }

    /// Scenario: `part_of`, `runs_on` and `member_of` fields hold an `Option` or a
    /// `Vec`, list several target types, or are declared twice.
    /// Guarantees: relationships with exactly one target cannot be declared with
    /// any other cardinality.
    #[test]
    fn rejects_other_cardinalities_for_single_target_relationships() {
        for marker in ["part_of", "runs_on", "member_of"] {
            for ty in ["Option<EntityKey>", "Vec<EntityKey>", "String"] {
                assert_eq!(
                    error(
                        r#"type = "node""#,
                        &format!("struct Node {{ #[{marker}(Core)] target: {ty} }}"),
                    ),
                    format!(
                        "a `{marker}` field must be a single `EntityKey`; only `connected_to` may \
                         hold an `Option` or a `Vec`"
                    ),
                );
            }
            assert_eq!(
                error(
                    r#"type = "node""#,
                    &format!("struct Node {{ #[{marker}(Core, Pipeline)] target: EntityKey }}"),
                ),
                format!(
                    "`{marker}` accepts exactly one target type; only `connected_to` may list \
                     several"
                ),
            );
            assert_eq!(
                error(
                    r#"type = "node""#,
                    &format!(
                        "struct Node {{ #[{marker}(A)] a: EntityKey, #[{marker}(B)] b: EntityKey }}"
                    ),
                ),
                format!(
                    "duplicate `{marker}` relationship; an entity has at most one `{marker}` target"
                ),
            );
        }
    }

    /// Scenario: `connected_to` fields use every supported shape, several target
    /// types, and more than one field.
    /// Guarantees: the only relationship without a target limit accepts all of them,
    /// and still rejects a field that holds no `EntityKey`.
    #[test]
    fn connected_to_accepts_any_number_of_targets() {
        let _ = try_expand(
            r#"type = "channel""#,
            "struct Channel {
                #[connected_to(Port)] one: EntityKey,
                #[connected_to(Port)] maybe: Option<EntityKey>,
                #[connected_to(Port, Node)] many: Vec<registry::EntityKey>,
            }",
        )
        .expect("every `connected_to` shape should expand");

        assert_eq!(
            error(
                r#"type = "channel""#,
                "struct Channel { #[connected_to(Port)] ports: Vec<String> }",
            ),
            "a `connected_to` field must be an `EntityKey`, `Option<EntityKey>`, or \
             `Vec<EntityKey>`",
        );
    }

    /// Scenario: a relationship marker has no target type, or a field has two markers.
    /// Guarantees: both are rejected instead of falling back to a default.
    #[test]
    fn rejects_malformed_relationship_markers() {
        for marker in ["#[part_of]", "#[part_of()]"] {
            assert_eq!(
                error(
                    r#"type = "node""#,
                    &format!("struct Node {{ {marker} target: EntityKey }}"),
                ),
                "`part_of` requires a target entity type, e.g. `#[part_of(Node)]`",
            );
        }
        assert_eq!(
            error(
                r#"type = "node""#,
                "struct Node { #[part_of(A)] #[runs_on(A)] target: EntityKey }",
            ),
            "field `target` declares more than one relationship",
        );
    }

    /// Scenario: an unmarked field holds an `EntityKey`, declares `uid`, or has no
    /// single value.
    /// Guarantees: it is rejected with a hint instead of becoming a wrong attribute.
    #[test]
    fn rejects_fields_that_are_not_attributes() {
        for ty in ["EntityKey", "Option<EntityKey>", "Vec<EntityKey>"] {
            assert_eq!(
                error(
                    r#"type = "node""#,
                    &format!("struct Node {{ owner: {ty} }}")
                ),
                "field `owner` holds an `EntityKey` and needs a relationship: `#[part_of]`, \
                 `#[runs_on]`, `#[member_of]`, or `#[connected_to]`",
            );
        }
        assert_eq!(
            error(r#"type = "node""#, "struct Node { uid: String }"),
            "`uid` cannot be declared; the registry assigns it",
        );
        for ty in ["Option<String>", "Vec<String>"] {
            assert_eq!(
                error(r#"type = "node""#, &format!("struct Node {{ id: {ty} }}")),
                "attribute `id` must have exactly one value, not an `Option` or `Vec`",
            );
        }
        assert_eq!(
            error(r#"type = "node""#, "struct Node { id: &'static str }"),
            "Unsupported attribute field type",
        );
    }

    /// Scenario: `#[entity]` is applied to an enum, a tuple struct, a unit struct, or
    /// a generic struct.
    /// Guarantees: only non-generic structs with named fields are accepted.
    #[test]
    fn rejects_unsupported_items() {
        let named = "#[entity] requires a struct with named fields; use `struct Name {}` for an \
                     entity without attributes";
        let cases = [
            (
                "enum Node { A }",
                "#[entity] can only be applied to structs",
            ),
            ("struct Node(String);", named),
            ("struct Node;", named),
            ("struct Node<T> { id: T }", "entity types cannot be generic"),
        ];
        for (item, expected) in cases {
            assert_eq!(error(r#"type = "node""#, item), expected, "item: {item}");
        }
    }
}
