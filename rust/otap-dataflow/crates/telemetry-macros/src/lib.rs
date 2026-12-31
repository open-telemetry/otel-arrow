// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Procedural macros to derive `MetricSetHandler` and `AttributeSetHandler` for structs.
//!
//! Container attributes:
//!   - `#[metrics(name = "my.metrics.name")]`
//!   - `#[attributes(name = "my.attributes.name")]`
//!     Field attributes:
//!   - `#[metric(name = "field.name", unit = "{unit}")]`
//!   - `#[attribute_key = "field.key"]`

use proc_macro::TokenStream;
use quote::{format_ident, quote};
use std::collections::HashSet;
use syn::parse_quote;
use syn::{
    Attribute, Data, DeriveInput, Fields, ItemStruct, LitStr, Token, parse_macro_input,
    spanned::Spanned,
};

struct ComponentTelemetryScopeArgs {
    urn: syn::Expr,
    target: LitStr,
}

impl syn::parse::Parse for ComponentTelemetryScopeArgs {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let mut urn = None;
        let mut target = None;

        while !input.is_empty() {
            let key: syn::Ident = input.parse()?;
            let _ = input.parse::<Token![=]>()?;

            if key == "urn" {
                if urn.is_some() {
                    return Err(syn::Error::new(key.span(), "duplicate `urn` argument"));
                }
                urn = Some(input.parse()?);
            } else if key == "target" {
                if target.is_some() {
                    return Err(syn::Error::new(key.span(), "duplicate `target` argument"));
                }
                target = Some(input.parse()?);
            } else {
                return Err(syn::Error::new(
                    key.span(),
                    "unsupported argument; expected `urn` or `target`",
                ));
            }

            if input.is_empty() {
                break;
            }
            let _ = input.parse::<Token![,]>()?;
        }

        Ok(Self {
            urn: urn.ok_or_else(|| input.error("missing `urn` argument"))?,
            target: target.ok_or_else(|| input.error("missing `target` argument"))?,
        })
    }
}

/// Binds the `otel_*` event macros in the current module subtree to one
/// registered component target.
///
/// The target is compile-time checked against `urn`. It is the URN without the
/// `urn:` prefix and with colon separators replaced by dots.
#[proc_macro]
pub fn otel_component_scope(input: TokenStream) -> TokenStream {
    let ComponentTelemetryScopeArgs { urn, target } =
        parse_macro_input!(input as ComponentTelemetryScopeArgs);
    let telemetry = quote!(::otel_arrow_dfe_telemetry);

    quote! {
        const _: () = #telemetry::_private::validate_component_target(#urn, #target);

        #[allow(unused_macros)]
        macro_rules! otel_debug {
            ($($tokens:tt)*) => {
                #telemetry::otel_debug!(
                    target: #target,
                    $($tokens)*
                )
            };
        }

        #[allow(unused_macros)]
        macro_rules! otel_info {
            ($($tokens:tt)*) => {
                #telemetry::otel_info!(
                    target: #target,
                    $($tokens)*
                )
            };
        }

        #[allow(unused_macros)]
        macro_rules! otel_warn {
            ($($tokens:tt)*) => {
                #telemetry::otel_warn!(
                    target: #target,
                    $($tokens)*
                )
            };
        }

        #[allow(unused_macros)]
        macro_rules! otel_error {
            ($($tokens:tt)*) => {
                #telemetry::otel_error!(
                    target: #target,
                    $($tokens)*
                )
            };
        }

        #[allow(unused_macros)]
        macro_rules! otel_event {
            ($($tokens:tt)*) => {
                #telemetry::otel_event!(
                    target: #target,
                    $($tokens)*
                )
            };
        }

    }
    .into()
}

/// Derive implementation of `otel_arrow_dfe_telemetry::metrics::MetricSetHandler` for a struct.
///
/// Container attribute:
///   - `#[metrics(name = "my.metrics.name")]`
///     Field attributes:
///   - `#[metric(name = "field.name", unit = "{unit}")]`
#[proc_macro_derive(MetricSetHandler, attributes(metrics, metric))]
pub fn derive_metric_set_handler(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);

    let input_span = input.span();
    let struct_ident = input.ident.clone();
    let generics = input.generics.clone();

    let mut metrics_name: Option<String> = None;

    for attr in &input.attrs {
        if let Some(name) = parse_metrics_name_attr(attr) {
            metrics_name = Some(name);
        }
    }
    let metrics_name = match metrics_name {
        Some(n) => n,
        None => {
            return syn::Error::new(input.span(), "missing #[metrics(name = \"...\")] on struct")
                .to_compile_error()
                .into();
        }
    };

    let fields = match &input.data {
        Data::Struct(s) => match &s.fields {
            Fields::Named(named) => &named.named,
            _ => {
                return syn::Error::new(
                    input_span,
                    "MetricSetHandler can only be derived for structs with named fields",
                )
                .to_compile_error()
                .into();
            }
        },
        _ => {
            return syn::Error::new(
                input.span(),
                "MetricSetHandler can only be derived for structs",
            )
            .to_compile_error()
            .into();
        }
    };

    // Collect metric fields (fields are included when they have #[metric(..)]).
    let mut metric_field_idents = Vec::new();
    let mut metric_field_units = Vec::new();
    let mut metric_field_names = Vec::new();
    let mut metric_field_briefs = Vec::new();
    let mut metric_field_instruments: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut metric_field_temporalities: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut metric_field_value_types: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut metric_field_clear_stmts: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut metric_field_needs_flush_checks: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut always_flush = false;

    for field in fields {
        let ident = field
            .ident
            .clone()
            .expect("MetricSetHandler only supports named struct fields");

        // Collect doc comments for brief (concatenate all lines)
        let mut brief_lines: Vec<String> = Vec::new();
        for attr in &field.attrs {
            if attr.meta.path().is_ident("doc")
                && let syn::Meta::NameValue(nv) = &attr.meta
                && let syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(ls),
                    ..
                }) = &nv.value
            {
                let line = ls.value().trim().to_string();
                if !line.is_empty() {
                    brief_lines.push(line);
                }
            }
        }
        let brief_combined = brief_lines.join(" ");

        // Find #[metric(...)]
        let mut name_attr: Option<String> = None;
        let mut unit_attr: Option<String> = None;
        for attr in &field.attrs {
            match parse_metric_field_attr(attr) {
                Ok(Some((maybe_name, unit))) => {
                    if maybe_name.is_some() {
                        name_attr = maybe_name;
                    }
                    unit_attr = Some(unit);
                }
                Ok(None) => {}
                Err(err) => return err.to_compile_error().into(),
            }
        }

        if let Some(unit) = unit_attr {
            let derived_name = ident.to_string().replace('_', ".");
            let final_name = name_attr.unwrap_or(derived_name);

            // Validate type path and instrument kind
            let (instrument_variant, temporality_variant, value_type_variant, instrument_ty_name) =
                match &field.ty {
                    syn::Type::Path(tp) => {
                        let seg_opt = tp.path.segments.last();
                        if let Some(seg) = seg_opt {
                            let ident_ty = seg.ident.to_string();

                            // Handle Mmsc separately -- it has no generic type parameter.
                            if ident_ty == "Mmsc" {
                                (
                                    quote!(otel_arrow_dfe_telemetry::descriptor::Instrument::Mmsc),
                                    quote!(Some(
                                        otel_arrow_dfe_telemetry::descriptor::Temporality::Delta
                                    )),
                                    quote!(
                                        otel_arrow_dfe_telemetry::descriptor::MetricValueType::F64
                                    ),
                                    ident_ty,
                                )
                            } else if ident_ty == "HistogramNormal"
                                || ident_ty == "HistogramDetailed"
                            {
                                (
                                    quote!(otel_arrow_dfe_telemetry::descriptor::Instrument::ExponentialHistogram),
                                    quote!(Some(otel_arrow_dfe_telemetry::descriptor::Temporality::Delta)),
                                    quote!(otel_arrow_dfe_telemetry::descriptor::MetricValueType::F64),
                                    ident_ty,
                                )
                            } else {
                                // Expect generic arguments <u64> or <f64>
                                let value_type_variant = match &seg.arguments {
                                    syn::PathArguments::AngleBracketed(ab) => {
                                        if ab.args.len() != 1 {
                                            return syn::Error::new(
                                        seg.ident.span(),
                                        "Metric field type must be one of Counter<u64|f64>, ObserveCounter<u64|f64>, UpDownCounter<u64|f64>, ObserveUpDownCounter<u64|f64>, Gauge<u64|f64>",
                                    )
                                    .to_compile_error()
                                    .into();
                                        }
                                        match ab.args.first() {
                                            Some(syn::GenericArgument::Type(syn::Type::Path(
                                                p,
                                            ))) if p.path.is_ident("u64") => {
                                                quote!(
                                                otel_arrow_dfe_telemetry::descriptor::MetricValueType::U64
                                            )
                                            }
                                            Some(syn::GenericArgument::Type(syn::Type::Path(
                                                p,
                                            ))) if p.path.is_ident("f64") => {
                                                quote!(
                                                otel_arrow_dfe_telemetry::descriptor::MetricValueType::F64
                                            )
                                            }
                                            _ => {
                                                return syn::Error::new(
                                            seg.ident.span(),
                                            "Metric field type must be one of Counter<u64|f64>, ObserveCounter<u64|f64>, UpDownCounter<u64|f64>, ObserveUpDownCounter<u64|f64>, Gauge<u64|f64>",
                                        )
                                        .to_compile_error()
                                        .into();
                                            }
                                        }
                                    }
                                    _ => {
                                        return syn::Error::new(
                                    seg.ident.span(),
                                    "Metric field type must be one of Counter<u64|f64>, ObserveCounter<u64|f64>, UpDownCounter<u64|f64>, ObserveUpDownCounter<u64|f64>, Gauge<u64|f64>",
                                )
                                .to_compile_error()
                                .into();
                                    }
                                };
                                let (instrument_variant, temporality_variant) = match ident_ty
                                    .as_str()
                                {
                                    "Counter" => (
                                        quote!(otel_arrow_dfe_telemetry::descriptor::Instrument::Counter),
                                        quote!(Some(
                                            otel_arrow_dfe_telemetry::descriptor::Temporality::Delta
                                        )),
                                    ),
                                    "ObserveCounter" => (
                                        quote!(otel_arrow_dfe_telemetry::descriptor::Instrument::Counter),
                                        quote!(Some(
                                            otel_arrow_dfe_telemetry::descriptor::Temporality::Cumulative
                                        )),
                                    ),
                                    "UpDownCounter" => (
                                        quote!(
                                        otel_arrow_dfe_telemetry::descriptor::Instrument::UpDownCounter
                                    ),
                                        quote!(Some(
                                            otel_arrow_dfe_telemetry::descriptor::Temporality::Cumulative
                                        )),
                                    ),
                                    "ObserveUpDownCounter" => (
                                        quote!(
                                        otel_arrow_dfe_telemetry::descriptor::Instrument::UpDownCounter
                                    ),
                                        quote!(Some(
                                            otel_arrow_dfe_telemetry::descriptor::Temporality::Cumulative
                                        )),
                                    ),
                                    "Gauge" => (
                                        quote!(otel_arrow_dfe_telemetry::descriptor::Instrument::Gauge),
                                        quote!(None),
                                    ),
                                    other => {
                                        return syn::Error::new(
                                            seg.ident.span(),
                                            format!("Unsupported metric instrument type: {other}"),
                                        )
                                        .to_compile_error()
                                        .into();
                                    }
                                };
                                (
                                    instrument_variant,
                                    temporality_variant,
                                    value_type_variant,
                                    ident_ty,
                                )
                            } // end of else (non-Mmsc types)
                        } else {
                            return syn::Error::new(
                                field.ty.span(),
                                "Unsupported metric field type",
                            )
                            .to_compile_error()
                            .into();
                        }
                    }
                    _ => {
                        return syn::Error::new(field.ty.span(), "Unsupported metric field type")
                            .to_compile_error()
                            .into();
                    }
                };

            let field_ident = ident;
            metric_field_idents.push(field_ident.clone());
            metric_field_units.push(unit);
            metric_field_names.push(final_name);
            metric_field_briefs.push(brief_combined);
            metric_field_instruments.push(instrument_variant);
            metric_field_temporalities.push(temporality_variant);
            metric_field_value_types.push(value_type_variant);

            match instrument_ty_name.as_str() {
                "Counter" => {
                    metric_field_clear_stmts.push(quote!( self.#field_ident.reset(); ));
                    metric_field_needs_flush_checks.push(quote!(
                        if !otel_arrow_dfe_telemetry::metrics::MetricValue::from(self.#field_ident.get()).is_zero() {
                            return true;
                        }
                    ));
                }
                "Mmsc" | "HistogramNormal" | "HistogramDetailed" => {
                    metric_field_clear_stmts.push(quote!( self.#field_ident.reset(); ));
                    metric_field_needs_flush_checks.push(quote!(
                        if !self.#field_ident.is_empty() {
                            return true;
                        }
                    ));
                }
                "UpDownCounter" | "ObserveCounter" | "ObserveUpDownCounter" | "Gauge" => {
                    always_flush = true;
                }
                _ => {}
            }
        }
    }

    let desc_ident = format_ident!("DESCRIPTOR");

    let generated = quote! {
        impl #generics otel_arrow_dfe_telemetry::metrics::MetricSetHandler for #struct_ident #generics {
            fn descriptor(&self) -> &'static otel_arrow_dfe_telemetry::descriptor::MetricsDescriptor {
                static #desc_ident: otel_arrow_dfe_telemetry::descriptor::MetricsDescriptor = otel_arrow_dfe_telemetry::descriptor::MetricsDescriptor {
                    name: #metrics_name,
                    metrics: &[
                            #( otel_arrow_dfe_telemetry::descriptor::MetricsField {
                                name: #metric_field_names,
                                unit: #metric_field_units,
                                brief: #metric_field_briefs,
                                instrument: #metric_field_instruments,
                                temporality: #metric_field_temporalities,
                                value_type: #metric_field_value_types
                            } ),*
                        ],
                    };
                &#desc_ident
            }
            fn snapshot_values(&self) -> ::std::vec::Vec<otel_arrow_dfe_telemetry::metrics::MetricValue> {
                let mut out = ::std::vec::Vec::with_capacity(self.descriptor().metrics.len());
                #( out.push(otel_arrow_dfe_telemetry::metrics::MetricValue::from(self.#metric_field_idents.get())); )*
                out
            }
            fn clear_values(&mut self) {
                #( #metric_field_clear_stmts )*
            }
            fn needs_flush(&self) -> bool {
                if #always_flush {
                    return true;
                }
                #( #metric_field_needs_flush_checks )*
                false
            }
        }
    };

    generated.into()
}

/// Derive implementation of `otel_arrow_dfe_telemetry::attributes::AttributeSetHandler` for a struct.
///
/// Container attribute:
///   - `#[attributes(name = "my.attributes.name")]`
///     Field attributes:
///   - `#[attribute_key = "field.key"]` (optional, defaults to field name with dots)
///   - `#[compose]` for fields that implement AttributeSetHandler
#[proc_macro_derive(AttributeSetHandler, attributes(attributes, attribute_key, compose))]
pub fn derive_attribute_set_handler(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);

    let input_span = input.span();
    let struct_ident = input.ident.clone();
    let generics = input.generics.clone();

    let mut attributes_name: Option<String> = None;

    for attr in &input.attrs {
        if let Some(name) = parse_attributes_name_attr(attr) {
            attributes_name = Some(name);
        }
    }
    let attributes_name = match attributes_name {
        Some(n) => n,
        None => {
            return syn::Error::new(
                input.span(),
                "missing #[attributes(name = \"...\")] on struct",
            )
            .to_compile_error()
            .into();
        }
    };

    let fields = match &input.data {
        Data::Struct(s) => match &s.fields {
            Fields::Named(named) => &named.named,
            _ => {
                return syn::Error::new(
                    input_span,
                    "AttributeSetHandler can only be derived for structs with named fields",
                )
                .to_compile_error()
                .into();
            }
        },
        _ => {
            return syn::Error::new(
                input.span(),
                "AttributeSetHandler can only be derived for structs",
            )
            .to_compile_error()
            .into();
        }
    };

    // Determine the telemetry crate root once and derive all paths from it.
    let root = telemetry_crate_root();

    // Choose path prefixes based on context
    let attr_handler_path = quote!(#root::attributes::AttributeSetHandler);
    let descriptor_path = quote!(#root::descriptor::AttributesDescriptor);
    let field_path = quote!(#root::descriptor::AttributeField);
    let value_type_path = quote!(#root::descriptor::AttributeValueType);
    let attr_value_path = quote!(#root::attributes::AttributeValue);

    // Path to the AttributeEnum trait, used for enum-typed attribute fields.
    let attr_enum_path = quote!(#root::attributes::AttributeEnum);
    let key_schema_path = quote!(#root::attributes::AttributeKeySchema);
    let key_schema_trait_path = quote!(#root::attributes::AttributeSetKeySchema);

    // Collect attribute fields and composed attribute sets
    let mut attr_field_idents = Vec::new();
    let mut attr_field_keys = Vec::new();
    let mut attr_field_descriptions = Vec::new();
    let mut attr_field_types: Vec<proc_macro2::TokenStream> = Vec::new();
    let mut attr_iter_values: Vec<proc_macro2::TokenStream> = Vec::new();

    let mut composed_field_idents = Vec::new();
    let mut composed_field_types = Vec::new();

    for field in fields {
        let ident = field
            .ident
            .clone()
            .expect("AttributeSetHandler only supports named struct fields");

        // Check if this field is marked with #[compose]
        let is_composed = field
            .attrs
            .iter()
            .any(|attr| attr.path().is_ident("compose"));

        if is_composed {
            // This field should implement AttributeSetHandler
            composed_field_idents.push(ident);
            composed_field_types.push(field.ty.clone());
            continue;
        }

        // Collect doc comments for description (concatenate all lines)
        let mut desc_lines: Vec<String> = Vec::new();
        for attr in &field.attrs {
            if attr.meta.path().is_ident("doc")
                && let syn::Meta::NameValue(nv) = &attr.meta
                && let syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(ls),
                    ..
                }) = &nv.value
            {
                let line = ls.value().trim().to_string();
                if !line.is_empty() {
                    desc_lines.push(line);
                }
            }
        }
        let description = if desc_lines.is_empty() {
            format!("{ident} field")
        } else {
            desc_lines.join(" ")
        };

        // Find #[attribute_key = "..."]
        let mut key_attr: Option<String> = None;
        for attr in &field.attrs {
            let key = match parse_attribute_field_attr(attr) {
                Ok(key) => key,
                Err(error) => return error.to_compile_error().into(),
            };
            if let Some(key) = key {
                key_attr = Some(key);
            }
        }
        let derived_key = ident.to_string().replace('_', ".");
        let final_key = key_attr.unwrap_or(derived_key);

        // Determine attribute value type based on field type
        let (attr_type, iter_value) = match &field.ty {
            syn::Type::Path(tp) => {
                let seg_opt = tp.path.segments.last();
                if let Some(seg) = seg_opt {
                    let ident_ty = seg.ident.to_string();
                    match ident_ty.as_str() {
                        "String" => (
                            quote!(#value_type_path::String),
                            quote!(#attr_value_path::String(self.#ident.clone())),
                        ),
                        "u32" | "u64" | "usize" => (
                            quote!(#value_type_path::Int),
                            quote!(#attr_value_path::UInt(self.#ident as u64)),
                        ),
                        "i32" | "i64" | "isize" => (
                            quote!(#value_type_path::Int),
                            quote!(#attr_value_path::Int(self.#ident as i64)),
                        ),
                        "f32" | "f64" => (
                            quote!(#value_type_path::Double),
                            quote!(#attr_value_path::Double(self.#ident as f64)),
                        ),
                        "bool" => (
                            quote!(#value_type_path::Boolean),
                            quote!(#attr_value_path::Boolean(self.#ident)),
                        ),
                        _ => {
                            // Check if it's a generic type like Cow<'static, str>
                            if let syn::PathArguments::AngleBracketed(ab) = &seg.arguments {
                                if ident_ty == "Cow" && ab.args.len() == 2 {
                                    // Assume Cow<'static, str>
                                    (
                                        quote!(#value_type_path::String),
                                        quote!(#attr_value_path::String(self.#ident.to_string())),
                                    )
                                } else {
                                    // Any other path type is treated as an `AttributeEnum`
                                    // (a closed-set enum attribute). Its string form is
                                    // produced via `AttributeEnum::as_str`; a non-enum type
                                    // yields a trait-bound error at the use site.
                                    (
                                        quote!(#value_type_path::String),
                                        quote!(#attr_value_path::String(
                                            #attr_enum_path::as_str(self.#ident).to_string()
                                        )),
                                    )
                                }
                            } else {
                                // Bare path type (e.g. an enum `Signal`): treat as AttributeEnum.
                                (
                                    quote!(#value_type_path::String),
                                    quote!(#attr_value_path::String(
                                        #attr_enum_path::as_str(self.#ident).to_string()
                                    )),
                                )
                            }
                        }
                    }
                } else {
                    return syn::Error::new(field.ty.span(), "Unsupported attribute field type")
                        .to_compile_error()
                        .into();
                }
            }
            _ => {
                return syn::Error::new(field.ty.span(), "Unsupported attribute field type")
                    .to_compile_error()
                    .into();
            }
        };

        attr_field_idents.push(ident);
        attr_field_keys.push(final_key);
        attr_field_descriptions.push(description);
        attr_field_types.push(attr_type);
        attr_iter_values.push(iter_value);
    }

    let desc_ident = format_ident!("ATTRIBUTES_DESCRIPTOR");
    let key_schema_entries = quote! {
        #(
            #key_schema_path::Key(#attr_field_keys),
        )*
        #(
            #key_schema_path::Composed(
                <#composed_field_types as #key_schema_trait_path>::KEY_SCHEMA,
            ),
        )*
    };

    // Generate the descriptor and iterator implementation
    if composed_field_idents.is_empty() {
        // Simple case: no composition.
        let generated = quote! {
            impl #generics #attr_handler_path for #struct_ident #generics {
                fn descriptor(&self) -> &'static #descriptor_path {
                    static #desc_ident: #descriptor_path = #descriptor_path {
                        name: #attributes_name,
                        fields: &[
                            #( #field_path {
                                key: #attr_field_keys,
                                brief: #attr_field_descriptions,
                                r#type: #attr_field_types
                            } ),*
                        ],
                    };
                    &#desc_ident
                }

                fn attribute_values(&self) -> ::std::borrow::Cow<'_, [#attr_value_path]> {
                    ::std::borrow::Cow::Owned(::std::vec![
                        #( #attr_iter_values ),*
                    ])
                }
            }

            impl #generics #key_schema_trait_path for #struct_ident #generics {
                const KEY_SCHEMA: &'static [#key_schema_path] = &[
                    #key_schema_entries
                ];
            }
        };
        generated.into()
    } else {
        // Composed descriptors are initialized once and shared as immutable metadata.
        let local_fields_len = attr_field_idents.len();

        let generated = quote! {
            impl #generics #attr_handler_path for #struct_ident #generics {
                fn descriptor(&self) -> &'static #descriptor_path {
                    static #desc_ident: ::std::sync::OnceLock<#descriptor_path> =
                        ::std::sync::OnceLock::new();

                    #desc_ident.get_or_init(|| {
                        // Calculate total field count
                        let mut total_fields = #local_fields_len;
                        #( total_fields += self.#composed_field_idents.descriptor().fields.len(); )*

                        // Create a vector to hold all fields
                        let mut all_fields = ::std::vec::Vec::with_capacity(total_fields);

                        // Add local fields
                        all_fields.extend_from_slice(&[
                            #( #field_path {
                                key: #attr_field_keys,
                                brief: #attr_field_descriptions,
                                r#type: #attr_field_types
                            } ),*
                        ]);

                        // Add fields from composed sets
                        #( all_fields.extend_from_slice(self.#composed_field_idents.descriptor().fields); )*

                        // Leak the vector to get a 'static reference
                        let fields_slice: &'static [#field_path] = ::std::boxed::Box::leak(all_fields.into_boxed_slice());

                        #descriptor_path {
                            name: #attributes_name,
                            fields: fields_slice,
                        }
                    })
                }

                fn attribute_values(&self) -> ::std::borrow::Cow<'_, [#attr_value_path]> {
                    let mut values = ::std::vec::Vec::with_capacity(self.descriptor().fields.len());
                    values.extend([
                        #( #attr_iter_values ),*
                    ]);
                    #(
                        match self.#composed_field_idents.attribute_values() {
                            ::std::borrow::Cow::Borrowed(child_values) => values.extend_from_slice(child_values),
                            ::std::borrow::Cow::Owned(child_values) => values.extend(child_values),
                        }
                    )*
                    ::std::borrow::Cow::Owned(values)
                }
            }

            impl #generics #key_schema_trait_path for #struct_ident #generics {
                const KEY_SCHEMA: &'static [#key_schema_path] = &[
                    #key_schema_entries
                ];
            }
        };
        generated.into()
    }
}

/// Returns the path prefix used to reference the telemetry crate from generated
/// code: `crate` when expanding inside `otel-arrow-dfe-telemetry` itself, and
/// `::otel_arrow_dfe_telemetry` for every downstream crate.
fn telemetry_crate_root() -> proc_macro2::TokenStream {
    let crate_name = std::env::var("CARGO_PKG_NAME").unwrap_or_default();
    if crate_name == "otel-arrow-dfe-telemetry" {
        quote!(crate)
    } else {
        quote!(::otel_arrow_dfe_telemetry)
    }
}

/// Converts a `CamelCase`/`PascalCase` identifier to `snake_case`.
fn to_snake_case(ident: &str) -> String {
    let mut out = String::with_capacity(ident.len() + 4);
    let mut prev_lower_or_digit = false;
    for ch in ident.chars() {
        if ch.is_uppercase() {
            if prev_lower_or_digit {
                out.push('_');
            }
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_lower_or_digit = false;
        } else {
            out.push(ch);
            prev_lower_or_digit = ch.is_lowercase() || ch.is_ascii_digit();
        }
    }
    out
}

/// Derive implementation of `otel_arrow_dfe_telemetry::attributes::AttributeEnum` for a
/// unit-only enum.
///
/// Each variant's string form defaults to the `snake_case` of its identifier and
/// can be overridden per variant with `#[attribute_value = "..."]`.
///
/// ```ignore
/// #[derive(Debug, Clone, Copy, AttributeEnum)]
/// pub enum Signal { Logs, Metrics, Traces }
/// // Signal::Logs.as_str() == "logs"; Signal::CARDINALITY == 3
/// ```
#[proc_macro_derive(AttributeEnum, attributes(attribute_value))]
pub fn derive_attribute_enum(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    let enum_ident = input.ident.clone();
    let generics = input.generics.clone();

    if !generics.params.is_empty() {
        return syn::Error::new(
            generics.span(),
            "AttributeEnum cannot be derived for generic enums; it is intended for simple \
             closed-set (unit-only) enums",
        )
        .to_compile_error()
        .into();
    }

    let data = match &input.data {
        Data::Enum(e) => e,
        _ => {
            return syn::Error::new(input.span(), "AttributeEnum can only be derived for enums")
                .to_compile_error()
                .into();
        }
    };

    let mut variant_idents = Vec::new();
    let mut variant_strings = Vec::new();
    for variant in &data.variants {
        if !matches!(variant.fields, Fields::Unit) {
            return syn::Error::new(
                variant.span(),
                "AttributeEnum can only be derived for enums with unit variants",
            )
            .to_compile_error()
            .into();
        }

        // Optional `#[attribute_value = "..."]` override for the variant string.
        let mut override_val: Option<String> = None;
        for attr in &variant.attrs {
            if attr.path().is_ident("attribute_value")
                && let syn::Meta::NameValue(nv) = &attr.meta
                && let syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(s),
                    ..
                }) = &nv.value
            {
                override_val = Some(s.value());
            }
        }

        let value = override_val.unwrap_or_else(|| to_snake_case(&variant.ident.to_string()));
        variant_idents.push(variant.ident.clone());
        variant_strings.push(value);
    }

    let cardinality = variant_idents.len();
    let indices: Vec<usize> = (0..cardinality).collect();

    let attr_enum_path = {
        let root = telemetry_crate_root();
        quote!(#root::attributes::AttributeEnum)
    };

    let generated = quote! {
        impl #attr_enum_path for #enum_ident {
            const CARDINALITY: usize = #cardinality;
            const VARIANTS: &'static [&'static str] = &[ #( #variant_strings ),* ];
            fn variant_index(self) -> usize {
                match self {
                    #( #enum_ident::#variant_idents => #indices, )*
                }
            }
        }
    };

    generated.into()
}

/// Derive macro implementing `AttributeGroupEnum` for a unit-only enum whose
/// variants each render a fixed combination of attribute values.
///
/// The container declares every key and the `AttributeEnum` that owns its
/// values; each variant lists the values it renders. Keys a variant omits are
/// not rendered. Underscores in keys become dots.
///
/// Example:
/// ```ignore
/// #[derive(Clone, Copy, AttributeGroupEnum)]
/// #[attribute_group(outcome = Outcome, error_type = ErrorType)]
/// enum Status {
///     #[attributes(outcome = "success")]
///     Success,
///     #[attributes(outcome = "failure", error_type = "timeout")]
///     Timeout,
/// }
/// ```
///
/// The generated code checks at compile time that every value belongs to its
/// key's enum and that no two variants render the same attributes.
#[proc_macro_derive(AttributeGroupEnum, attributes(attribute_group, attributes))]
pub fn derive_attribute_group_enum(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match build_attribute_group_enum_impl(&input) {
        Ok(generated) => generated.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

fn build_attribute_group_enum_impl(input: &DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let enum_ident = &input.ident;
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new(
            input.generics.span(),
            "AttributeGroupEnum cannot be derived for generic enums",
        ));
    }
    let Data::Enum(data) = &input.data else {
        return Err(syn::Error::new(
            input.span(),
            "AttributeGroupEnum can only be derived for enums",
        ));
    };
    let declared = parse_attribute_group_attr(&input.attrs)?.ok_or_else(|| {
        syn::Error::new(
            input.span(),
            "AttributeGroupEnum requires #[attribute_group(key = Enum, ...)]",
        )
    })?;
    let mut declared_keys = Vec::new();
    for (key, _) in &declared {
        if declared_keys.contains(key) {
            return Err(syn::Error::new(
                input.span(),
                format!("duplicate attribute group key `{key}`"),
            ));
        }
        declared_keys.push(key.clone());
    }

    let mut variant_idents = Vec::new();
    let mut rows = Vec::new();
    for variant in &data.variants {
        if !matches!(variant.fields, Fields::Unit) {
            return Err(syn::Error::new(
                variant.span(),
                "AttributeGroupEnum can only be derived for enums with unit variants",
            ));
        }
        let mut row: Vec<Option<String>> = vec![None; declared_keys.len()];
        let mut found = false;
        for attr in variant
            .attrs
            .iter()
            .filter(|a| a.path().is_ident("attributes"))
        {
            if found {
                return Err(syn::Error::new(
                    attr.span(),
                    "a variant accepts only one #[attributes(...)]",
                ));
            }
            found = true;
            attr.parse_nested_meta(|meta| {
                let ident = meta
                    .path
                    .get_ident()
                    .ok_or_else(|| meta.error("attribute keys must be identifiers"))?;
                let key = ident.to_string().replace('_', ".");
                let position = declared_keys
                    .iter()
                    .position(|declared| *declared == key)
                    .ok_or_else(|| {
                        meta.error(format!("key `{key}` is not declared in #[attribute_group]"))
                    })?;
                if row[position].is_some() {
                    return Err(meta.error(format!("duplicate attribute key `{key}`")));
                }
                let value: LitStr = meta.value()?.parse()?;
                row[position] = Some(value.value());
                Ok(())
            })?;
        }
        if !found {
            return Err(syn::Error::new(
                variant.span(),
                "each AttributeGroupEnum variant requires #[attributes(key = \"value\", ...)]",
            ));
        }
        variant_idents.push(variant.ident.clone());
        rows.push(row);
    }

    let crate_root = telemetry_crate_root();
    let group_path = quote!(#crate_root::attributes::AttributeGroupEnum);
    let enum_path = quote!(#crate_root::attributes::AttributeEnum);
    let cardinality = variant_idents.len();
    let indices = 0..cardinality;
    let values = rows.iter().flatten().map(|value| match value {
        Some(value) => quote!(Some(#value)),
        None => quote!(None),
    });
    let value_types = declared.iter().map(|(_, ty)| ty);
    Ok(quote! {
        impl #group_path for #enum_ident {
            const CARDINALITY: usize = #cardinality;
            const KEYS: &'static [&'static str] = &[ #( #declared_keys ),* ];
            const VALUES: &'static [Option<&'static str>] = &[ #( #values ),* ];
            fn variant_index(self) -> usize {
                match self {
                    #( #enum_ident::#variant_idents => #indices, )*
                }
            }
        }

        const _: () = assert!(
            #crate_root::attributes::is_valid_attribute_group(
                <#enum_ident as #group_path>::CARDINALITY,
                <#enum_ident as #group_path>::KEYS,
                <#enum_ident as #group_path>::VALUES,
                &[ #( #declared_keys ),* ],
                &[ #( <#value_types as #enum_path>::VARIANTS ),* ],
            ),
            "attribute group values must belong to their declared enums and be distinct per variant"
        );
    })
}

/// Attribute macro that injects `#[repr(C, align(64))]` and wires up the MetricSetHandler derive
/// and descriptor name via a container attribute.
/// Usage:
///   #[otel_arrow_dfe_telemetry_macros::metric_set(name = "my")]
///   pub struct MyMetrics { #[metric(name = "x", unit = "{unit}")] x: Counter<u64>, ... }
#[proc_macro_attribute]
pub fn metric_set(attr: TokenStream, item: TokenStream) -> TokenStream {
    // Parse arguments: `name = "..."` plus optional
    // `registration_attributes = Path` / `measurement_attributes = Path`.
    let args = proc_macro2::TokenStream::from(attr);
    let mut name_val: Option<String> = None;
    let mut registration_attrs: Option<syn::Type> = None;
    let mut measurement_attrs: Option<syn::Type> = None;
    if let Err(err) = syn::parse::Parser::parse2(
        |input: syn::parse::ParseStream<'_>| -> syn::Result<()> {
            while !input.is_empty() {
                let ident: syn::Ident = input.parse()?;
                let _: syn::Token![=] = input.parse()?;
                if ident == "name" {
                    let lit: LitStr = input.parse()?;
                    name_val = Some(lit.value());
                } else if ident == "registration_attributes" {
                    registration_attrs = Some(input.parse()?);
                } else if ident == "measurement_attributes" {
                    measurement_attrs = Some(input.parse()?);
                } else {
                    return Err(syn::Error::new(
                        ident.span(),
                        format!("unknown metric_set argument `{ident}`"),
                    ));
                }
                if input.peek(syn::Token![,]) {
                    let _: syn::Token![,] = input.parse()?;
                }
            }
            Ok(())
        },
        args,
    ) {
        return err.to_compile_error().into();
    }

    let metrics_name = match name_val {
        Some(n) => n,
        None => {
            return syn::Error::new(
                proc_macro2::Span::call_site(),
                "missing `name = \"...\"` in metric_set attribute",
            )
            .to_compile_error()
            .into();
        }
    };

    // Parse the struct item
    let mut s = parse_macro_input!(item as ItemStruct);

    // Inject #[repr(C, align(64))]
    let repr_attr: Attribute = parse_quote!(#[repr(C, align(64))]);
    // Only add if not already present
    let has_repr = s.attrs.iter().any(|a| a.path().is_ident("repr"));
    if !has_repr {
        s.attrs.push(repr_attr);
    }

    // Ensure the MetricSetHandler derive is attached
    let derive_attr: Attribute =
        parse_quote!(#[derive(otel_arrow_dfe_telemetry_macros::MetricSetHandler)]);
    s.attrs.push(derive_attr);

    // Add container descriptor attribute consumed by the derive
    let metrics_attr: Attribute = parse_quote!(#[metrics(name = #metrics_name)]);
    s.attrs.push(metrics_attr);

    let struct_ident = s.ident.clone();

    let crate_root = telemetry_crate_root();

    let marker_impl = if let (Some(registration_ty), Some(measurement_ty)) =
        (&registration_attrs, &measurement_attrs)
    {
        quote! {
            impl #crate_root::metrics::RegistrationMetricSetHandler for #struct_ident {
                type RegistrationAttributes = #registration_ty;
            }

            impl #crate_root::metrics::MeasurementMetricSetHandler for #struct_ident {
                type MeasurementAttributes = #measurement_ty;
            }

            const _: () = {
                #crate_root::metrics::check_cardinality(
                    <#measurement_ty as #crate_root::attributes::MeasurementAttributeSet>::CARDINALITY,
                );
                if #crate_root::attributes::has_item_attribute_key_collision(
                    <#registration_ty as #crate_root::attributes::AttributeSetKeySchema>::KEY_SCHEMA,
                    <#measurement_ty as #crate_root::attributes::MeasurementAttributeSet>::DESCRIPTORS,
                ) {
                    panic!("registration and measurement item attribute keys must not overlap");
                }
            };

            impl #struct_ident {
                /// Registers this metric set with the supplied scope registrar and fixed attributes.
                #[must_use]
                pub fn register<R>(
                    registrar: &R,
                    registration_attrs: &#registration_ty,
                ) -> #crate_root::metrics::MeasurementMetricSet<Self>
                where
                    R: #crate_root::metrics::MetricSetRegistrar,
                {
                    #crate_root::metrics::MetricSetRegistrar::register_registration_and_measurement_metric_set::<Self>(
                        registrar,
                        registration_attrs,
                    )
                }
            }
        }
    } else if let Some(ty) = &registration_attrs {
        quote! {
            impl #crate_root::metrics::RegistrationMetricSetHandler for #struct_ident {
                type RegistrationAttributes = #ty;
            }

            impl #struct_ident {
                /// Registers this metric set with the supplied scope registrar and fixed attributes.
                #[must_use]
                pub fn register<R>(
                    registrar: &R,
                    registration_attrs: &#ty,
                ) -> #crate_root::metrics::MetricSet<Self>
                where
                    R: #crate_root::metrics::MetricSetRegistrar,
                {
                    #crate_root::metrics::MetricSetRegistrar::register_registration_metric_set::<Self>(
                        registrar,
                        registration_attrs,
                    )
                }
            }
        }
    } else if let Some(ty) = &measurement_attrs {
        quote! {
            impl #crate_root::metrics::MeasurementMetricSetHandler for #struct_ident {
                type MeasurementAttributes = #ty;
            }

            // Compile-time cardinality budget check: hard build error when the
            // measurement attribute set's cardinality exceeds the budget.
            const _: () = #crate_root::metrics::check_cardinality(
                <#ty as #crate_root::attributes::MeasurementAttributeSet>::CARDINALITY,
            );

            impl #struct_ident {
                /// Registers this metric set with the supplied scope registrar.
                #[must_use]
                pub fn register<R>(
                    registrar: &R,
                ) -> #crate_root::metrics::MeasurementMetricSet<Self>
                where
                    R: #crate_root::metrics::MetricSetRegistrar,
                {
                    #crate_root::metrics::MetricSetRegistrar::register_measurement_metric_set::<Self>(
                        registrar,
                    )
                }
            }
        }
    } else {
        quote! {
            impl #struct_ident {
                /// Registers this metric set with the supplied scope registrar.
                #[must_use]
                pub fn register<R>(
                    registrar: &R,
                ) -> #crate_root::metrics::MetricSet<Self>
                where
                    R: #crate_root::metrics::MetricSetRegistrar,
                {
                    #crate_root::metrics::MetricSetRegistrar::register_metric_set::<Self>(
                        registrar,
                    )
                }
            }
        }
    };

    quote!( #s #marker_impl ).into()
}

#[derive(Debug, Default)]
struct AttributeSetArgs {
    name: Option<String>,
    scope: bool,
    item: bool,
    registration: bool,
    measurement: bool,
}

fn parse_attribute_set_args(args: proc_macro2::TokenStream) -> syn::Result<AttributeSetArgs> {
    let mut parsed = AttributeSetArgs::default();
    syn::parse::Parser::parse2(
        |input: syn::parse::ParseStream<'_>| -> syn::Result<()> {
            while !input.is_empty() {
                let ident: syn::Ident = input.parse()?;
                if ident == "name" {
                    let _: syn::Token![=] = input.parse()?;
                    let lit: LitStr = input.parse()?;
                    parsed.name = Some(lit.value());
                } else if ident == "scope" {
                    parsed.scope = true;
                } else if ident == "item" {
                    parsed.item = true;
                } else if ident == "registration" {
                    parsed.registration = true;
                } else if ident == "measurement" {
                    parsed.measurement = true;
                } else {
                    return Err(syn::Error::new(
                        ident.span(),
                        format!("unknown attribute_set argument `{ident}`"),
                    ));
                }
                if input.peek(syn::Token![,]) {
                    let _: syn::Token![,] = input.parse()?;
                }
            }
            Ok(())
        },
        args,
    )?;

    if parsed.scope && (parsed.item || parsed.registration || parsed.measurement) {
        return Err(syn::Error::new(
            proc_macro2::Span::call_site(),
            "`scope` cannot be combined with item modes",
        ));
    }
    if parsed.scope && parsed.name.is_none() {
        return Err(syn::Error::new(
            proc_macro2::Span::call_site(),
            "`scope` requires `name = \"...\"`",
        ));
    }
    if parsed.registration && !parsed.item {
        return Err(syn::Error::new(
            proc_macro2::Span::call_site(),
            "`registration` requires `item`",
        ));
    }
    if parsed.measurement && !parsed.item {
        return Err(syn::Error::new(
            proc_macro2::Span::call_site(),
            "`measurement` requires `item`",
        ));
    }
    if parsed.name.is_some() && parsed.item {
        return Err(syn::Error::new(
            proc_macro2::Span::call_site(),
            "`name` cannot be combined with `item`",
        ));
    }
    if parsed.item && parsed.registration == parsed.measurement {
        return Err(syn::Error::new(
            proc_macro2::Span::call_site(),
            "`item` requires exactly one of `registration` or `measurement`",
        ));
    }
    if !parsed.scope && !parsed.item {
        return Err(syn::Error::new(
            proc_macro2::Span::call_site(),
            "missing `scope, name = \"...\"` or `item, registration|measurement` in attribute_set attribute",
        ));
    }

    Ok(parsed)
}

/// Declares either a named scope attribute set or an emitted-item attribute set.
///
/// ```ignore
/// #[attribute_set(scope, name = "node.scope")] // scope attributes
/// #[attribute_set(item, registration)] // fixed item attributes
/// #[attribute_set(item, measurement)] // per-recording metric item attributes
/// ```
#[proc_macro_attribute]
pub fn attribute_set(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = match parse_attribute_set_args(proc_macro2::TokenStream::from(attr)) {
        Ok(args) => args,
        Err(error) => return error.to_compile_error().into(),
    };

    // Parse the struct item
    let mut s = parse_macro_input!(item as ItemStruct);

    let has_group = match &s.fields {
        Fields::Named(named) => named
            .named
            .iter()
            .any(|field| is_flatten_field(field) || option_inner_type(&field.ty).is_some()),
        _ => false,
    };
    if has_group && !args.measurement {
        return syn::Error::new(
            s.span(),
            "#[flatten] and Option fields are only supported in measurement attribute sets",
        )
        .to_compile_error()
        .into();
    }

    let measurement_impl = if args.measurement {
        match build_measurement_attribute_set_impl_for_fields(&s.ident, &s.fields, s.span()) {
            Ok(measurement_impl) => measurement_impl,
            Err(error) => return error.to_compile_error().into(),
        }
    } else {
        proc_macro2::TokenStream::new()
    };
    let attributes_name = match args.name {
        Some(name) if name.is_empty() => {
            return syn::Error::new(s.span(), "attribute set name must not be empty")
                .to_compile_error()
                .into();
        }
        Some(name) => name,
        None => format!("{}.item", to_snake_case(&s.ident.to_string())),
    };

    // Item attribute sets implement AttributeSetHandler so future signal
    // emitters can serialize their values without depending on metric buckets.
    // Flattened groups and optional fields render a variable set of keys, which
    // AttributeSetHandler's fixed field list cannot represent, so sets containing
    // them are measurement-only and keep their field helper attributes out of
    // the output.
    if has_group {
        if let Fields::Named(named) = &mut s.fields {
            for field in &mut named.named {
                field.attrs.retain(|attr| {
                    !attr.path().is_ident("flatten") && !attr.path().is_ident("attribute_key")
                });
            }
        }
        return quote!( #s #measurement_impl ).into();
    }
    let derive_attr: Attribute =
        parse_quote!(#[derive(otel_arrow_dfe_telemetry_macros::AttributeSetHandler)]);
    s.attrs.push(derive_attr);

    // Add container descriptor attribute consumed by the derive
    let attributes_attr: Attribute = parse_quote!(#[attributes(name = #attributes_name)]);
    s.attrs.push(attributes_attr);

    quote!( #s #measurement_impl ).into()
}

/// Builds the `MeasurementAttributeSet` trait implementation. The bucket index is a dense mixed-radix encoding where the
/// first declared field is the low-order digit.
fn build_measurement_attribute_set_impl_for_fields(
    struct_ident: &syn::Ident,
    fields: &Fields,
    span: proc_macro2::Span,
) -> syn::Result<proc_macro2::TokenStream> {
    let fields = match fields {
        Fields::Named(named) => &named.named,
        _ => {
            return Err(syn::Error::new(
                span,
                "measurement attributes require named fields",
            ));
        }
    };

    let crate_root = telemetry_crate_root();
    let enum_path = quote!(#crate_root::attributes::AttributeEnum);
    let group_path = quote!(#crate_root::attributes::AttributeGroupEnum);
    let descriptor_path = quote!(#crate_root::descriptor::MeasurementAttributeDescriptor);

    let mut cardinalities = Vec::new();
    let mut descriptors = Vec::new();
    let mut variant_indices = Vec::new();
    let mut seen_keys = HashSet::new();
    for field in fields {
        if field.attrs.iter().any(|a| a.path().is_ident("compose")) {
            return Err(syn::Error::new(
                field.span(),
                "measurement attributes do not support #[compose] fields",
            ));
        }
        let ident = field.ident.clone().expect("named field must have an ident");
        let ty = &field.ty;
        let mut key_attr: Option<String> = None;
        for attr in &field.attrs {
            if let Some(key) = parse_attribute_field_attr(attr)? {
                key_attr = Some(key);
            }
        }
        if field
            .attrs
            .iter()
            .any(|attr| attr.path().is_ident("attribute_group"))
        {
            return Err(syn::Error::new(
                field.span(),
                "declare groups with #[derive(AttributeGroupEnum)] and include them with #[flatten]",
            ));
        }
        if is_flatten_field(field) {
            if key_attr.is_some() {
                return Err(syn::Error::new(
                    field.span(),
                    "#[flatten] fields take their keys from the group",
                ));
            }
            cardinalities.push(quote!(<#ty as #group_path>::CARDINALITY));
            descriptors.push(quote! {
                #descriptor_path::Group {
                    keys: <#ty as #group_path>::KEYS,
                    values: <#ty as #group_path>::VALUES,
                }
            });
            variant_indices.push(quote!(#group_path::variant_index(self.#ident)));
            continue;
        }

        let key = key_attr.unwrap_or_else(|| ident.to_string().replace('_', "."));
        if !seen_keys.insert(key.clone()) {
            return Err(syn::Error::new(
                field.span(),
                format!("duplicate measurement attribute key `{key}`"),
            ));
        }
        if let Some(inner) = option_inner_type(ty) {
            let radix = quote!((1usize + <#inner as #enum_path>::CARDINALITY));
            cardinalities.push(radix.clone());
            descriptors.push(quote! {
                #descriptor_path::Group {
                    keys: &[#key],
                    values: {
                        const VALUES: [Option<&'static str>; #radix] =
                            #crate_root::attributes::optional_attribute_values(
                                <#inner as #enum_path>::VARIANTS,
                            );
                        &VALUES
                    },
                }
            });
            variant_indices.push(quote! {
                match self.#ident {
                    None => 0usize,
                    Some(value) => 1usize + #enum_path::variant_index(value),
                }
            });
        } else {
            cardinalities.push(quote!(<#ty as #enum_path>::CARDINALITY));
            descriptors.push(quote! {
                #descriptor_path::Enum {
                    key: #key,
                    variants: <#ty as #enum_path>::VARIANTS,
                }
            });
            variant_indices.push(quote!(#enum_path::variant_index(self.#ident)));
        }
    }

    if descriptors.is_empty() {
        return Err(syn::Error::new(
            span,
            "measurement attributes require at least one enum field",
        ));
    }

    Ok(quote! {
        impl #crate_root::attributes::MeasurementAttributeSet for #struct_ident {
            const CARDINALITY: usize = 1usize #( * #cardinalities )*;

            const DESCRIPTORS: &'static [#descriptor_path] = &[ #( #descriptors, )* ];

            fn bucket_index(&self) -> usize {
                let mut idx = 0usize;
                let mut stride = 1usize;
                #(
                    idx += #variant_indices * stride;
                    stride *= #cardinalities;
                )*
                let _ = stride;
                idx
            }
        }

        const _: () = assert!(
            #crate_root::attributes::has_unique_measurement_keys(
                <#struct_ident as #crate_root::attributes::MeasurementAttributeSet>::DESCRIPTORS,
            ),
            "measurement attribute fields must render distinct keys"
        );
    })
}

fn is_flatten_field(field: &syn::Field) -> bool {
    field
        .attrs
        .iter()
        .any(|attr| attr.path().is_ident("flatten"))
}

/// Returns `T` for a field typed `Option<T>`.
fn option_inner_type(ty: &syn::Type) -> Option<&syn::Type> {
    let syn::Type::Path(path) = ty else {
        return None;
    };
    if path.qself.is_some() {
        return None;
    }
    let segment = path.path.segments.last()?;
    if segment.ident != "Option" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &segment.arguments else {
        return None;
    };
    match args.args.first() {
        Some(syn::GenericArgument::Type(inner)) if args.args.len() == 1 => Some(inner),
        _ => None,
    }
}

/// Parses a container `#[attribute_group(key = EnumType, ...)]` into wire keys and value enums.
fn parse_attribute_group_attr(
    attrs: &[Attribute],
) -> syn::Result<Option<Vec<(String, syn::Type)>>> {
    let mut groups = attrs
        .iter()
        .filter(|attr| attr.path().is_ident("attribute_group"));
    let Some(attr) = groups.next() else {
        return Ok(None);
    };
    if let Some(duplicate) = groups.next() {
        return Err(syn::Error::new(
            duplicate.span(),
            "an enum accepts only one #[attribute_group]",
        ));
    }
    let entries = attr.parse_args_with(
        syn::punctuated::Punctuated::<AttributeGroupEntry, syn::Token![,]>::parse_terminated,
    )?;
    if entries.is_empty() {
        return Err(syn::Error::new(
            attr.span(),
            "#[attribute_group] requires at least one `key = Enum` entry",
        ));
    }
    Ok(Some(
        entries
            .into_iter()
            .map(|entry| (entry.key.to_string().replace('_', "."), entry.ty))
            .collect(),
    ))
}

struct AttributeGroupEntry {
    key: syn::Ident,
    ty: syn::Type,
}

impl syn::parse::Parse for AttributeGroupEntry {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let key = input.parse()?;
        let _: syn::Token![=] = input.parse()?;
        let ty = input.parse()?;
        Ok(Self { key, ty })
    }
}

fn parse_metrics_name_attr(attr: &Attribute) -> Option<String> {
    if !attr.path().is_ident("metrics") {
        return None;
    }
    let mut out: Option<String> = None;
    let _ = attr.parse_nested_meta(|meta| {
        if meta.path.is_ident("name") {
            let s: LitStr = meta.value()?.parse()?;
            out = Some(s.value());
        }
        Ok(())
    });
    out
}

fn parse_metric_field_attr(attr: &Attribute) -> syn::Result<Option<(Option<String>, String)>> {
    if !attr.path().is_ident("metric") {
        return Ok(None);
    }
    let mut name: Option<String> = None;
    let mut unit: Option<String> = None;
    attr.parse_nested_meta(|meta| {
        if meta.path.is_ident("name") {
            let s: LitStr = meta.value()?.parse()?;
            name = Some(s.value());
        } else if meta.path.is_ident("unit") {
            let s: LitStr = meta.value()?.parse()?;
            unit = Some(s.value());
        } else {
            return Err(meta.error("unsupported metric argument; expected `name` or `unit`"));
        }
        Ok(())
    })?;
    let unit = unit.ok_or_else(|| {
        syn::Error::new(
            attr.span(),
            "metric field attribute requires the `unit` argument",
        )
    })?;
    Ok(Some((name, unit)))
}

fn parse_attributes_name_attr(attr: &Attribute) -> Option<String> {
    if !attr.path().is_ident("attributes") {
        return None;
    }
    let mut out: Option<String> = None;
    let _ = attr.parse_nested_meta(|meta| {
        if meta.path.is_ident("name") {
            let s: LitStr = meta.value()?.parse()?;
            out = Some(s.value());
        }
        Ok(())
    });
    out
}

fn parse_attribute_field_attr(attr: &Attribute) -> syn::Result<Option<String>> {
    if !attr.path().is_ident("attribute_key") {
        return Ok(None);
    }
    let syn::Meta::NameValue(name_value) = &attr.meta else {
        return Err(syn::Error::new(
            attr.span(),
            "attribute_key must use the form #[attribute_key = \"...\"]",
        ));
    };
    let syn::Expr::Lit(syn::ExprLit {
        lit: syn::Lit::Str(value),
        ..
    }) = &name_value.value
    else {
        return Err(syn::Error::new(
            name_value.value.span(),
            "attribute_key value must be a string literal",
        ));
    };
    Ok(Some(value.value()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: component telemetry scope arguments are supplied in either possible order.
    /// Guarantees: named arguments parse independently of their source order.
    #[test]
    fn component_telemetry_scope_arguments_accept_any_order() {
        let permutations = [
            r#"urn = COMPONENT_URN, target = "otel.processor.transform""#,
            r#"target = "otel.processor.transform", urn = COMPONENT_URN"#,
        ];

        for arguments in permutations {
            let parsed = syn::parse_str::<ComponentTelemetryScopeArgs>(arguments)
                .expect("named component telemetry scope arguments should parse in any order");
            assert_eq!(parsed.target.value(), "otel.processor.transform");
        }
    }

    /// Scenario: a component telemetry scope repeats one named argument.
    /// Guarantees: duplicate arguments are rejected instead of silently replacing a value.
    #[test]
    fn component_telemetry_scope_arguments_reject_duplicates() {
        let err = syn::parse_str::<ComponentTelemetryScopeArgs>(
            r#"urn = COMPONENT_URN, target = "otel.processor.transform", target = "otel.exporter.transform""#,
        )
        .err()
        .expect("duplicate component telemetry scope arguments should fail");

        assert_eq!(err.to_string(), "duplicate `target` argument");
    }

    /// Scenario: A metric field declares the supported name and unit arguments.
    /// Guarantees: The parser returns both values without an error.
    #[test]
    fn metric_field_arguments_accept_name_and_unit() {
        let attr: Attribute = parse_quote!(#[metric(name = "dropped.items", unit = "{item}")]);

        let parsed = parse_metric_field_attr(&attr).expect("supported arguments should parse");

        assert_eq!(
            parsed,
            Some((Some("dropped.items".to_string()), "{item}".to_string()))
        );
    }

    /// Scenario: A metric field declares a unit without overriding its derived name.
    /// Guarantees: The parser accepts the unit and leaves the optional name unset.
    #[test]
    fn metric_field_arguments_accept_unit_without_name() {
        let attr: Attribute = parse_quote!(#[metric(unit = "{item}")]);

        let parsed = parse_metric_field_attr(&attr).expect("a metric name is optional");

        assert_eq!(parsed, Some((None, "{item}".to_string())));
    }

    /// Scenario: A metric field declares a custom name without declaring a unit.
    /// Guarantees: The parser rejects the field instead of silently omitting the metric.
    #[test]
    fn metric_field_arguments_require_unit() {
        let attr: Attribute = parse_quote!(#[metric(name = "dropped.items")]);

        let err = parse_metric_field_attr(&attr).expect_err("metric fields require a unit");

        assert_eq!(
            err.to_string(),
            "metric field attribute requires the `unit` argument"
        );
    }

    /// Scenario: A metric field attempts to declare registration attributes inline.
    /// Guarantees: The parser rejects registration attributes instead of silently ignoring them.
    #[test]
    fn metric_field_arguments_reject_registration_attributes() {
        let attr: Attribute =
            parse_quote!(#[metric(unit = "{item}", registration_attrs(signal = "logs"))]);

        let err = parse_metric_field_attr(&attr)
            .expect_err("registration attributes are not metric field arguments");

        assert_eq!(
            err.to_string(),
            "unsupported metric argument; expected `name` or `unit`"
        );
    }

    /// Scenario: A metric field argument name contains a typo.
    /// Guarantees: The parser reports the unknown argument instead of accepting partial metadata.
    #[test]
    fn metric_field_arguments_reject_unknown_arguments() {
        let attr: Attribute = parse_quote!(#[metric(unit = "{item}", registration_attr = "logs")]);

        let err = parse_metric_field_attr(&attr).expect_err("unknown metric arguments should fail");

        assert_eq!(
            err.to_string(),
            "unsupported metric argument; expected `name` or `unit`"
        );
    }

    /// Scenario: measurement fields resolve to the same explicit attribute key.
    /// Guarantees: macro expansion rejects duplicate item keys.
    #[test]
    fn measurement_attribute_set_rejects_duplicate_keys() {
        let attributes: ItemStruct = syn::parse_str(
            r#"
            struct Attributes {
                #[attribute_key = "outcome"]
                dropped: Outcome,
                #[attribute_key = "outcome"]
                expired: Outcome,
            }
            "#,
        )
        .expect("test attribute set should parse");

        let error = build_measurement_attribute_set_impl_for_fields(
            &attributes.ident,
            &attributes.fields,
            attributes.span(),
        )
        .expect_err("duplicate measurement keys should fail");
        assert_eq!(
            error.to_string(),
            "duplicate measurement attribute key `outcome`"
        );
    }

    /// Scenario: an attribute group enum declares two #[attribute_group] attributes.
    /// Guarantees: the duplicate is a compile error instead of being silently ignored.
    #[test]
    fn attribute_group_enum_rejects_duplicate_declarations() {
        let input: DeriveInput = syn::parse_str(
            r#"
            #[attribute_group(outcome = Outcome)]
            #[attribute_group(error_type = ErrorType)]
            enum Status {
                #[attributes(outcome = "success")]
                Success,
            }
            "#,
        )
        .expect("test enum should parse");

        let error = build_attribute_group_enum_impl(&input)
            .expect_err("duplicate attribute groups should fail");
        assert_eq!(
            error.to_string(),
            "an enum accepts only one #[attribute_group]"
        );
    }

    /// Scenario: a group variant renders a key its enum does not declare.
    /// Guarantees: undeclared keys are rejected instead of being silently dropped.
    #[test]
    fn attribute_group_enum_rejects_undeclared_variant_keys() {
        let input: DeriveInput = syn::parse_str(
            r#"
            #[attribute_group(outcome = Outcome)]
            enum Status {
                #[attributes(outcome = "failure", error_type = "timeout")]
                Timeout,
            }
            "#,
        )
        .expect("test enum should parse");

        let error =
            build_attribute_group_enum_impl(&input).expect_err("undeclared keys should fail");
        assert_eq!(
            error.to_string(),
            "key `error.type` is not declared in #[attribute_group]"
        );
    }

    /// Scenario: a group variant has no #[attributes] declaration.
    /// Guarantees: every variant must state what it renders.
    #[test]
    fn attribute_group_enum_requires_variant_attributes() {
        let input: DeriveInput = syn::parse_str(
            r#"
            #[attribute_group(outcome = Outcome)]
            enum Status {
                Success,
            }
            "#,
        )
        .expect("test enum should parse");

        let error = build_attribute_group_enum_impl(&input)
            .expect_err("missing variant attributes should fail");
        assert!(error.to_string().contains("requires #[attributes"));
    }

    /// Scenario: a measurement field still uses the removed field-level #[attribute_group].
    /// Guarantees: the old syntax fails with a pointer to the derive and #[flatten].
    #[test]
    fn measurement_attribute_set_rejects_field_level_groups() {
        let attributes: ItemStruct = syn::parse_str(
            r#"
            struct Attributes {
                #[attribute_group(outcome = Outcome, error_type = ErrorType)]
                status: OutcomeStatus,
            }
            "#,
        )
        .expect("test attribute set should parse");

        let error = build_measurement_attribute_set_impl_for_fields(
            &attributes.ident,
            &attributes.fields,
            attributes.span(),
        )
        .expect_err("field-level groups should fail");
        assert!(error.to_string().contains("#[derive(AttributeGroupEnum)]"));
    }

    /// Scenario: an optional field and a plain field resolve to the same key.
    /// Guarantees: optional fields participate in macro-time duplicate-key rejection.
    #[test]
    fn measurement_attribute_set_rejects_duplicate_optional_keys() {
        let attributes: ItemStruct = syn::parse_str(
            r#"
            struct Attributes {
                signal: SignalType,
                #[attribute_key = "signal"]
                other: Option<SignalType>,
            }
            "#,
        )
        .expect("test attribute set should parse");

        let error = build_measurement_attribute_set_impl_for_fields(
            &attributes.ident,
            &attributes.fields,
            attributes.span(),
        )
        .expect_err("duplicate optional keys should fail");
        assert_eq!(
            error.to_string(),
            "duplicate measurement attribute key `signal`"
        );
    }

    /// Scenario: a measurement attribute set contains a composed field.
    /// Guarantees: composition is rejected before bucket code generation.
    #[test]
    fn measurement_attribute_set_rejects_composed_fields() {
        let attributes: ItemStruct = syn::parse_str(
            r#"
            struct Attributes {
                #[compose]
                shared: Shared,
            }
            "#,
        )
        .expect("test attribute set should parse");

        let error = build_measurement_attribute_set_impl_for_fields(
            &attributes.ident,
            &attributes.fields,
            attributes.span(),
        )
        .expect_err("composed measurement fields should fail");
        assert_eq!(
            error.to_string(),
            "measurement attributes do not support #[compose] fields"
        );
    }

    /// Scenario: a measurement attribute set omits field annotations.
    /// Guarantees: every field is accepted as an attribute without a marker.
    #[test]
    fn measurement_attribute_set_accepts_unannotated_fields() {
        let attributes: ItemStruct = syn::parse_str(
            r#"
            struct Attributes {
                signal: Signal,
                #[attribute_key = "error.type"]
                outcome: Outcome,
            }
            "#,
        )
        .expect("test attribute set should parse");

        let generated = build_measurement_attribute_set_impl_for_fields(
            &attributes.ident,
            &attributes.fields,
            attributes.span(),
        )
        .expect("every measurement field should be included as an attribute");
        assert!(generated.to_string().contains("error.type"));

        let fields = match attributes.fields {
            Fields::Named(fields) => fields.named,
            _ => unreachable!("test input has named fields"),
        };
        assert!(fields[0].attrs.is_empty());
        assert_eq!(
            fields[1]
                .attrs
                .iter()
                .filter(|attribute| attribute.path().is_ident("attribute_key"))
                .count(),
            1
        );
    }

    /// Scenario: an attribute-key override omits its string value.
    /// Guarantees: malformed overrides produce a targeted macro error.
    #[test]
    fn attribute_key_requires_a_string_value() {
        let attr: Attribute = parse_quote!(#[attribute_key]);

        let error = parse_attribute_field_attr(&attr)
            .expect_err("an attribute key without a value should fail");
        assert_eq!(
            error.to_string(),
            "attribute_key must use the form #[attribute_key = \"...\"]"
        );
    }

    /// Scenario: a named attribute set is declared for telemetry scope attributes.
    /// Guarantees: scope declarations require the explicit `scope` keyword.
    #[test]
    fn scope_attribute_sets_require_the_scope_keyword() {
        let scope = parse_attribute_set_args(quote::quote!(scope, name = "test.scope"))
            .expect("explicit scope attribute sets should parse");
        assert_eq!(scope.name.as_deref(), Some("test.scope"));
        assert!(scope.scope);

        let error = parse_attribute_set_args(quote::quote!(name = "test.scope"))
            .expect_err("named attribute sets without a scope must fail");
        assert_eq!(
            error.to_string(),
            "missing `scope, name = \"...\"` or `item, registration|measurement` in attribute_set attribute"
        );
    }

    /// Scenario: registration and measurement attribute sets use a schema name.
    /// Guarantees: names are reserved for explicitly declared scope attribute sets.
    #[test]
    fn item_attribute_sets_cannot_be_named() {
        for (args, expected_error) in [
            (
                quote::quote!(item, measurement, name = "test.measurement"),
                "`name` cannot be combined with `item`",
            ),
            (
                quote::quote!(item, registration, name = "test.registration"),
                "`name` cannot be combined with `item`",
            ),
            (
                quote::quote!(name = "test.measurement", measurement),
                "`measurement` requires `item`",
            ),
            (
                quote::quote!(name = "test.registration", registration),
                "`registration` requires `item`",
            ),
        ] {
            let error = parse_attribute_set_args(args)
                .expect_err("item attribute sets must not declare names");
            assert_eq!(error.to_string(), expected_error);
        }
    }
}
