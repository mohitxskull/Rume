//! Implementation of `#[derive(Model)]`.

use std::collections::BTreeSet;

use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::{format_ident, quote};
use syn::{Attribute, Data, DeriveInput, Fields, LitStr, Path, Type, parse_quote};

pub(crate) fn expand(input: TokenStream) -> TokenStream {
    match syn::parse::<DeriveInput>(input).and_then(expand_derive) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

struct ModelAttrs {
    table: String,
    crate_path: Path,
}

#[derive(Default)]
struct FieldAttrs {
    key: bool,
    column: Option<String>,
    default: bool,
    tenant: bool,
    belongs_to: bool,
    belongs_to_column: Option<String>,
    has_one: bool,
    has_many: bool,
    has_column: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RelationshipKind {
    BelongsTo,
    HasOne,
    HasMany,
}

struct RelationshipField {
    ident: syn::Ident,
    target: Type,
    fk_column: String,
    kind: RelationshipKind,
}

struct ModelField {
    ident: syn::Ident,
    ty: Type,
    column: String,
    key: bool,
    default: bool,
    tenant: bool,
}

fn expand_derive(input: DeriveInput) -> syn::Result<TokenStream2> {
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "Model cannot be derived for generic structs in V1; use concrete field types",
        ));
    }

    let attrs = parse_model_attrs(&input.attrs)?;

    let named_fields = match &input.data {
        Data::Struct(data_struct) => match &data_struct.fields {
            Fields::Named(fields) => &fields.named,
            Fields::Unit | Fields::Unnamed(_) => {
                return Err(syn::Error::new_spanned(
                    &input,
                    "Model can only be derived for structs with named fields",
                ));
            }
        },
        Data::Union(data_union) => {
            return Err(syn::Error::new(
                data_union.union_token.span,
                "Model cannot be derived for unions",
            ));
        }
        Data::Enum(data_enum) => {
            return Err(syn::Error::new(
                data_enum.enum_token.span,
                "Model cannot be derived for enums",
            ));
        }
    };

    let mut fields = Vec::new();
    let mut relationships = Vec::new();
    let mut seen_columns = BTreeSet::new();
    for field in named_fields {
        let Some(ident) = &field.ident else {
            continue;
        };
        let raw_name = ident.to_string();
        let base_name = raw_name.strip_prefix("r#").unwrap_or(&raw_name);
        if base_name.starts_with("eager_")
            || matches!(
                base_name,
                "query"
                    | "find"
                    | "TABLE"
                    | "COLUMNS"
                    | "PRIMARY_KEY"
                    | "create"
                    | "update"
                    | "new"
                    | "execute"
                    | "set_column"
                    | "column_value"
                    | "factory"
            )
        {
            return Err(syn::Error::new_spanned(
                ident,
                format!(
                    "Model field '{base_name}' collides with a generated associated item; rename the field"
                ),
            ));
        }

        let field_attrs = parse_field_attrs(&field.attrs)?;

        let kind = match (
            field_attrs.belongs_to,
            field_attrs.has_one,
            field_attrs.has_many,
        ) {
            (true, false, false) => Some(RelationshipKind::BelongsTo),
            (false, true, false) => Some(RelationshipKind::HasOne),
            (false, false, true) => Some(RelationshipKind::HasMany),
            (false, false, false) => None,
            _ => {
                return Err(syn::Error::new_spanned(
                    ident,
                    "a Model field may be at most one of #[belongs_to], #[has_one], or #[has_many]",
                ));
            }
        };

        if let Some(kind) = kind {
            let expected = match kind {
                RelationshipKind::BelongsTo => "BelongsTo",
                RelationshipKind::HasOne => "HasOne",
                RelationshipKind::HasMany => "HasMany",
            };
            let target = relationship_target(&field.ty, expected)?;
            let fk_column = field_attrs
                .belongs_to_column
                .or(field_attrs.has_column)
                .unwrap_or_else(|| match kind {
                    RelationshipKind::BelongsTo => format!("{base_name}_id"),
                    RelationshipKind::HasOne | RelationshipKind::HasMany => {
                        format!("{}_id", to_snake_case(&input.ident.to_string()))
                    }
                });
            validate_sql_identifier(&fk_column, ident.span(), "column")?;
            // A belongs-to FK lives on this table, so it is one of our columns.
            // Has-one/has-many FKs live on the child table.
            if kind == RelationshipKind::BelongsTo && !seen_columns.insert(fk_column.clone()) {
                return Err(syn::Error::new_spanned(
                    ident,
                    format!("duplicate Model column '{fk_column}'"),
                ));
            }
            relationships.push(RelationshipField {
                ident: ident.clone(),
                target,
                fk_column,
                kind,
            });
            continue;
        }

        let column = field_attrs.column.unwrap_or_else(|| base_name.to_string());
        validate_sql_identifier(&column, ident.span(), "column")?;
        if !seen_columns.insert(column.clone()) {
            return Err(syn::Error::new_spanned(
                ident,
                format!("duplicate Model column '{column}'"),
            ));
        }

        fields.push(ModelField {
            ident: ident.clone(),
            ty: field.ty.clone(),
            column,
            key: field_attrs.key,
            default: field_attrs.default,
            tenant: field_attrs.tenant,
        });
    }

    let keys: Vec<&ModelField> = fields.iter().filter(|field| field.key).collect();

    let tenants: Vec<&ModelField> = fields.iter().filter(|field| field.tenant).collect();
    if tenants.len() > 1 {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "Model allows at most one #[tenant] field",
        ));
    }
    if let Some(field) = tenants.first()
        && !is_string(&field.ty)
    {
        return Err(syn::Error::new_spanned(
            &field.ident,
            "Model #[tenant] field must be String",
        ));
    }

    let primary_key = match keys.as_slice() {
        [key] => key,
        [] => {
            return Err(syn::Error::new_spanned(
                &input.ident,
                "Model requires exactly one #[key] field",
            ));
        }
        [_, extra, ..] => {
            return Err(syn::Error::new_spanned(
                &extra.ident,
                "Model allows exactly one #[key] field",
            ));
        }
    };

    let crate_path = &attrs.crate_path;
    let table = &attrs.table;
    let struct_ident = &input.ident;
    let vis = &input.vis;
    let columns: Vec<&str> = fields
        .iter()
        .map(|field| field.column.as_str())
        .chain(
            relationships
                .iter()
                .filter(|rel| rel.kind == RelationshipKind::BelongsTo)
                .map(|rel| rel.fk_column.as_str()),
        )
        .collect();
    let pk_ident = &primary_key.ident;
    let pk_column = &primary_key.column;
    let pk_ty = &primary_key.ty;

    let tenant = tenants.first().copied();
    let tenant_model = tenant
        .map(|field| {
            let ident = &field.ident;
            let column = &field.column;
            quote! {
                const TENANT_COLUMN: ::core::option::Option<&'static str> =
                    ::core::option::Option::Some(#column);

                fn tenant_condition(
                    tenant_id: &str,
                ) -> ::core::option::Option<#crate_path::Condition> {
                    ::core::option::Option::Some(Self::#ident.eq(tenant_id.to_string()))
                }
            }
        })
        .unwrap_or_default();
    let tenant_create = tenant
        .map(|field| {
            let ident = &field.ident;
            quote! {
                /// Sets the tenant column from an explicit scope.
                pub fn for_tenant(
                    mut self,
                    scope: &#crate_path::TenantScope<#struct_ident>,
                ) -> Self {
                    self = self.#ident(scope.tenant_id().to_string());
                    self
                }
            }
        })
        .unwrap_or_default();

    let column_consts = fields.iter().map(|field| {
        let ident = &field.ident;
        let ty = &field.ty;
        let column = &field.column;
        quote! {
            /// Typed column handle generated by `#[derive(Model)]`.
            pub const #ident: #crate_path::Column<#ty> =
                #crate_path::Column::new(#table, #column);
        }
    });

    let column_value_arms = fields
        .iter()
        .map(|field| {
            let ident = &field.ident;
            let column = &field.column;
            quote! {
                #column => ::core::option::Option::Some(
                    #crate_path::DbValue::from(::core::clone::Clone::clone(&self.#ident)),
                ),
            }
        })
        .chain(relationships.iter().filter_map(|rel| {
            if rel.kind != RelationshipKind::BelongsTo {
                return None;
            }
            let ident = &rel.ident;
            let fk = &rel.fk_column;
            Some(quote! {
                #fk => ::core::option::Option::Some(self.#ident.key().clone()),
            })
        }));

    let field_inits = fields.iter().map(|field| {
        let ident = &field.ident;
        let ty = &field.ty;
        let column = &field.column;
        if field.default {
            quote! {
                #ident: match row.get_opt::<#ty>(#column) {
                    ::core::result::Result::Ok(::core::option::Option::Some(value)) => value,
                    ::core::result::Result::Ok(::core::option::Option::None)
                    | ::core::result::Result::Err(
                        #crate_path::PersistenceError::ColumnNotFound(_)
                    ) => ::core::default::Default::default(),
                    ::core::result::Result::Err(err) => {
                        return ::core::result::Result::Err(err);
                    }
                },
            }
        } else {
            quote! {
                #ident: row.get::<#ty>(#column)?,
            }
        }
    });

    let relationship_inits = relationships.iter().map(|rel| {
        let ident = &rel.ident;
        let fk = &rel.fk_column;
        match rel.kind {
            RelationshipKind::BelongsTo => quote! {
                #ident: #crate_path::BelongsTo::from_value(row.get_value(#fk)?.clone()),
            },
            RelationshipKind::HasOne => quote! {
                #ident: #crate_path::HasOne::new(#fk, row.get_value(#pk_column)?.clone()),
            },
            RelationshipKind::HasMany => quote! {
                #ident: #crate_path::HasMany::new(#fk, row.get_value(#pk_column)?.clone()),
            },
        }
    });

    let eager_loaders: Vec<TokenStream2> = relationships
        .iter()
        .map(|rel| expand_eager_loader(crate_path, struct_ident, rel))
        .collect();

    let create_ident = format_ident!("{struct_ident}Create");
    let update_ident = format_ident!("{struct_ident}Update");
    let required_tys: Vec<&Type> = fields
        .iter()
        .filter(|field| !field.default && !is_option(&field.ty))
        .map(|field| &field.ty)
        .collect();
    let required_columns: Vec<&str> = fields
        .iter()
        .filter(|field| !field.default && !is_option(&field.ty))
        .map(|field| field.column.as_str())
        .collect();

    let create_setters = fields.iter().map(|field| {
        let ident = &field.ident;
        let column = &field.column;
        let ty = &field.ty;
        quote! {
            /// Sets this column on the insert builder.
            pub fn #ident(mut self, value: #ty) -> Self {
                self.inner = self.inner.set(#column, value);
                self
            }
        }
    });

    let update_setters = fields.iter().map(|field| {
        let ident = &field.ident;
        let column = &field.column;
        let ty = &field.ty;
        quote! {
            /// Sets this column on the update builder.
            pub fn #ident(mut self, value: #ty) -> Self {
                self.inner = self.inner.set(#column, value);
                self
            }
        }
    });

    let factory_ident = format_ident!("{struct_ident}Factory");
    let field_tys: Vec<&Type> = fields.iter().map(|field| &field.ty).collect();
    let factory_fields = fields.iter().map(|field| {
        let ident = &field.ident;
        let ty = &field.ty;
        quote! { #ident: ::core::option::Option<#ty>, }
    });
    let factory_inits = fields.iter().map(|field| {
        let ident = &field.ident;
        quote! { #ident: ::core::option::Option::None, }
    });
    let factory_build_fields = fields.iter().map(|field| {
        let ident = &field.ident;
        quote! { #ident: self.#ident.unwrap_or_default(), }
    });
    let factory_overrides = fields.iter().map(|field| {
        let ident = &field.ident;
        let ty = &field.ty;
        let setter = format_ident!("with_{ident}");
        quote! {
            /// Overrides this field.
            pub fn #setter(mut self, value: #ty) -> Self {
                self.#ident = ::core::option::Option::Some(value);
                self
            }
        }
    });
    let factory_create_stmts = fields.iter().map(|field| {
        let ident = &field.ident;
        if field.default || is_option(&field.ty) {
            quote! {
                if let ::core::option::Option::Some(value) = self.#ident {
                    builder = builder.#ident(value);
                }
            }
        } else {
            quote! {
                builder = builder.#ident(
                    self.#ident.unwrap_or_default(),
                );
            }
        }
    });

    let factory_rel_fields = relationships.iter().map(|rel| {
        let ident = &rel.ident;
        let target = &rel.target;
        let ty = match rel.kind {
            RelationshipKind::BelongsTo => quote!(#crate_path::BelongsTo<#target>),
            RelationshipKind::HasOne => quote!(#crate_path::HasOne<#target>),
            RelationshipKind::HasMany => quote!(#crate_path::HasMany<#target>),
        };
        quote! {
            #ident: ::core::option::Option<#ty>,
        }
    });
    let factory_rel_inits = relationships.iter().map(|rel| {
        let ident = &rel.ident;
        quote! {
            #ident: ::core::option::Option::None,
        }
    });
    let factory_rel_overrides = relationships.iter().map(|rel| {
        let ident = &rel.ident;
        let target = &rel.target;
        let setter = format_ident!("with_{ident}");
        let ty = match rel.kind {
            RelationshipKind::BelongsTo => quote!(#crate_path::BelongsTo<#target>),
            RelationshipKind::HasOne => quote!(#crate_path::HasOne<#target>),
            RelationshipKind::HasMany => quote!(#crate_path::HasMany<#target>),
        };
        quote! {
            /// Overrides this relationship.
            pub fn #setter(mut self, value: #ty) -> Self {
                self.#ident = ::core::option::Option::Some(value);
                self
            }
        }
    });
    let factory_rel_build = relationships.iter().map(|rel| {
        let ident = &rel.ident;
        let default = match rel.kind {
            RelationshipKind::BelongsTo => quote!(#crate_path::BelongsTo::unset),
            RelationshipKind::HasOne => quote!(#crate_path::HasOne::empty),
            RelationshipKind::HasMany => quote!(#crate_path::HasMany::empty),
        };
        quote! {
            #ident: self.#ident.unwrap_or_else(#default),
        }
    });
    let factory_rel_create = relationships.iter().filter_map(|rel| {
        if rel.kind != RelationshipKind::BelongsTo {
            return None;
        }
        let ident = &rel.ident;
        let fk = &rel.fk_column;
        Some(quote! {
            if let ::core::option::Option::Some(value) = self.#ident {
                builder = builder.set_column(#fk, value.key().clone());
            }
        })
    });

    Ok(quote! {
        #[allow(non_upper_case_globals)]
        impl #struct_ident {
            /// The table this model maps to.
            pub const TABLE: &'static str = #table;

            /// Column names selected when hydrating this model.
            pub const COLUMNS: &'static [&'static str] = &[#(#columns),*];

            /// Primary key column used by [`Self::find`].
            pub const PRIMARY_KEY: &'static str = #pk_column;

            #(#column_consts)*

            /// Starts a typed query for this model.
            pub fn query() -> #crate_path::ModelQuery<Self> {
                <Self as #crate_path::Model>::query()
            }

            /// Finds a row by primary key.
            pub async fn find<B>(
                backend: &B,
                key: #pk_ty,
            ) -> ::core::result::Result<
                ::core::option::Option<Self>,
                #crate_path::PersistenceError,
            >
            where
                B: #crate_path::DatabaseBackend + ?Sized,
                #pk_ty: ::core::convert::Into<#crate_path::DbValue>,
            {
                <Self as #crate_path::Model>::query()
                    .filter(Self::#pk_ident.eq(key))
                    .first(backend)
                    .await
            }

            /// Starts a typed insert for this model.
            pub fn create() -> #create_ident {
                #create_ident::new()
            }

            /// Starts a typed update for this row.
            pub fn update(&self) -> #update_ident
            where
                #pk_ty: ::core::clone::Clone + ::core::convert::Into<#crate_path::DbValue>,
            {
                #update_ident {
                    inner: #crate_path::ModelUpdate::new(Self::PRIMARY_KEY, self.#pk_ident.clone()),
                }
            }

            /// Starts a test factory with no overrides.
            pub fn factory() -> #factory_ident {
                #factory_ident::new()
            }
        }

        /// Typed insert builder generated by `#[derive(Model)]`.
        #vis struct #create_ident {
            inner: #crate_path::ModelCreate<#struct_ident>,
        }

        impl #create_ident {
            /// Creates an insert builder with this model's required columns.
            pub fn new() -> Self {
                Self {
                    inner: #crate_path::ModelCreate::new([#(#required_columns),*]),
                }
            }

            /// Sets an arbitrary column. Unknown columns are rejected at execution.
            pub fn set_column(
                mut self,
                column: &'static str,
                value: impl ::core::convert::Into<#crate_path::DbValue>,
            ) -> Self {
                self.inner = self.inner.set(column, value);
                self
            }

            /// Required columns that have not been set.
            pub fn missing(&self) -> ::std::vec::Vec<&'static str> {
                self.inner.missing()
            }

            /// Compiles the insert without executing it.
            pub fn build_insert(
                &self,
                dialect: #crate_path::SqlDialect,
            ) -> ::core::result::Result<#crate_path::BuiltQuery, #crate_path::PersistenceError> {
                self.inner.build_insert(dialect)
            }

            #tenant_create

            /// Explicitly bypasses tenant scoping (administrative use).
            pub fn unscoped(mut self) -> Self {
                self.inner = self.inner.unscoped();
                self
            }

            #(#create_setters)*

            /// Executes the insert and returns the stored row.
            pub async fn execute<E: #crate_path::QueryExecutor>(
                self,
                executor: E,
            ) -> ::core::result::Result<#struct_ident, #crate_path::PersistenceError>
            {
                self.inner.execute(executor).await
            }
        }

        impl ::core::default::Default for #create_ident {
            fn default() -> Self {
                Self::new()
            }
        }

        /// Typed update builder generated by `#[derive(Model)]`.
        #vis struct #update_ident {
            inner: #crate_path::ModelUpdate<#struct_ident>,
        }

        impl #update_ident {
            /// Sets an arbitrary column. Unknown columns are rejected at execution.
            pub fn set_column(
                mut self,
                column: &'static str,
                value: impl ::core::convert::Into<#crate_path::DbValue>,
            ) -> Self {
                self.inner = self.inner.set(column, value);
                self
            }

            /// Compiles the update without executing it.
            pub fn build_update(
                &self,
                dialect: #crate_path::SqlDialect,
            ) -> ::core::result::Result<#crate_path::BuiltQuery, #crate_path::PersistenceError> {
                self.inner.build_update(dialect)
            }

            /// Scopes this update to `scope`'s tenant.
            pub fn for_tenant(
                mut self,
                scope: &#crate_path::TenantScope<#struct_ident>,
            ) -> ::core::result::Result<Self, #crate_path::PersistenceError> {
                self.inner = self.inner.for_tenant(scope)?;
                ::core::result::Result::Ok(self)
            }

            /// Explicitly bypasses tenant scoping (administrative use).
            pub fn unscoped(mut self) -> Self {
                self.inner = self.inner.unscoped();
                self
            }

            #(#update_setters)*

            /// Executes the update and returns the reloaded row.
            pub async fn execute<E: #crate_path::QueryExecutor>(
                self,
                executor: E,
            ) -> ::core::result::Result<#struct_ident, #crate_path::PersistenceError>
            {
                self.inner.execute(executor).await
            }
        }

        /// Test factory generated by `#[derive(Model)]`.
        #vis struct #factory_ident {
            #(#factory_fields)*
            #(#factory_rel_fields)*
        }

        impl #factory_ident {
            /// Creates a factory with no overrides.
            pub fn new() -> Self {
                Self {
                    #(#factory_inits)*
                    #(#factory_rel_inits)*
                }
            }

            #(#factory_overrides)*
            #(#factory_rel_overrides)*

            /// Builds the model, using `Default` for unset fields.
            pub fn build(self) -> #struct_ident
            where
                #(#field_tys: ::core::default::Default,)*
            {
                #struct_ident {
                    #(#factory_build_fields)*
                    #(#factory_rel_build)*
                }
            }

            /// Inserts the model.
            ///
            /// Unset `#[default]` and `Option` columns are omitted so the
            /// database default or `NULL` applies.
            pub async fn create<E: #crate_path::QueryExecutor>(
                self,
                executor: E,
            ) -> ::core::result::Result<#struct_ident, #crate_path::PersistenceError>
            where
                #(#required_tys: ::core::default::Default,)*
            {
                let mut builder = #struct_ident::create();
                #(#factory_create_stmts)*
                #(#factory_rel_create)*
                builder.execute(executor).await
            }
        }

        impl ::core::default::Default for #factory_ident {
            fn default() -> Self {
                Self::new()
            }
        }

        impl #crate_path::Model for #struct_ident {
            const TABLE: &'static str = #table;
            const COLUMNS: &'static [&'static str] = &[#(#columns),*];
            const PRIMARY_KEY: &'static str = #pk_column;
            type Key = #pk_ty;

            #tenant_model

            fn column_value(
                &self,
                column: &str,
            ) -> ::core::option::Option<#crate_path::DbValue> {
                match column {
                    #(#column_value_arms)*
                    _ => ::core::option::Option::None,
                }
            }

            fn find_by_key<'a, B>(
                backend: &'a B,
                key: Self::Key,
            ) -> #crate_path::ModelFuture<
                'a,
                ::core::result::Result<
                    ::core::option::Option<Self>,
                    #crate_path::PersistenceError,
                >,
            >
            where
                B: #crate_path::DatabaseBackend + ?Sized,
            {
                ::std::boxed::Box::pin(async move { Self::find(backend, key).await })
            }
        }

        impl #crate_path::FromRow for #struct_ident {
            fn from_row(
                row: &#crate_path::DbRow,
            ) -> ::core::result::Result<Self, #crate_path::PersistenceError> {
                ::core::result::Result::Ok(Self {
                    #(#field_inits)*
                    #(#relationship_inits)*
                })
            }
        }

        #(#eager_loaders)*
    })
}

fn parse_model_attrs(attrs: &[Attribute]) -> syn::Result<ModelAttrs> {
    let mut table: Option<String> = None;
    let mut crate_path: Path = parse_quote!(::rume::model);

    for attr in attrs {
        if !attr.path().is_ident("model") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("table") {
                let lit: LitStr = meta.value()?.parse()?;
                table = Some(lit.value());
                Ok(())
            } else if meta.path.is_ident("crate") {
                let lit: LitStr = meta.value()?.parse()?;
                crate_path = lit.parse::<Path>()?;
                Ok(())
            } else {
                Err(syn::Error::new_spanned(
                    meta.path,
                    "unknown #[model(...)] attribute; expected `table = \"...\"` or `crate = \"...\"`",
                ))
            }
        })?;
    }

    let table = table.ok_or_else(|| {
        syn::Error::new(
            Span::call_site(),
            "Model requires a struct-level #[model(table = \"...\")] attribute",
        )
    })?;
    validate_sql_identifier(&table, Span::call_site(), "table")?;

    Ok(ModelAttrs { table, crate_path })
}

fn parse_field_attrs(attrs: &[Attribute]) -> syn::Result<FieldAttrs> {
    let mut parsed = FieldAttrs::default();
    for attr in attrs {
        if attr.path().is_ident("key") {
            parsed.key = true;
        } else if attr.path().is_ident("default") {
            parsed.default = true;
        } else if attr.path().is_ident("tenant") {
            parsed.tenant = true;
        } else if attr.path().is_ident("belongs_to") {
            parsed.belongs_to = true;
            parse_relationship_column(attr, &mut parsed.belongs_to_column)?;
        } else if attr.path().is_ident("has_one") {
            parsed.has_one = true;
            parse_relationship_column(attr, &mut parsed.has_column)?;
        } else if attr.path().is_ident("has_many") {
            parsed.has_many = true;
            parse_relationship_column(attr, &mut parsed.has_column)?;
        } else if attr.path().is_ident("column") {
            let lit: LitStr = attr.parse_args()?;
            parsed.column = Some(lit.value());
        }
    }
    Ok(parsed)
}

fn is_option(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Path(path)
            if path.qself.is_none()
                && path
                    .path
                    .segments
                    .last()
                    .is_some_and(|segment| segment.ident == "Option")
    )
}

fn is_string(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Path(path)
            if path.qself.is_none()
                && path
                    .path
                    .segments
                    .last()
                    .is_some_and(|segment| segment.ident == "String")
    )
}

fn relationship_target(ty: &Type, expected: &str) -> syn::Result<Type> {
    if let Type::Path(path) = ty
        && let Some(segment) = path.path.segments.last()
        && segment.ident == expected
        && let syn::PathArguments::AngleBracketed(args) = &segment.arguments
        && args.args.len() == 1
        && let Some(syn::GenericArgument::Type(target)) = args.args.first()
    {
        return Ok(target.clone());
    }

    Err(syn::Error::new_spanned(
        ty,
        format!("relationship fields must have type {expected}<T>"),
    ))
}

fn parse_relationship_column(attr: &Attribute, slot: &mut Option<String>) -> syn::Result<()> {
    if matches!(attr.meta, syn::Meta::Path(_)) {
        return Ok(());
    }
    attr.parse_nested_meta(|meta| {
        if meta.path.is_ident("column") || meta.path.is_ident("foreign_key") {
            let lit: LitStr = meta.value()?.parse()?;
            *slot = Some(lit.value());
            Ok(())
        } else {
            Err(meta.error(
                "unknown relationship option; expected `column = \"...\"` or `foreign_key = \"...\"`",
            ))
        }
    })
}

fn to_snake_case(value: &str) -> String {
    let mut out = String::new();
    for (index, ch) in value.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if index > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

fn to_pascal_case(value: &str) -> String {
    value
        .split('_')
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => {
                    let mut out = first.to_ascii_uppercase().to_string();
                    out.push_str(chars.as_str());
                    out
                }
                None => String::new(),
            }
        })
        .collect()
}

/// Generates the eager loader for one relationship: a loader struct
/// implementing [`EagerLoad`] plus `Model::eager_<field>()`.
///
/// The loader batches one child query for the whole parent slice and attaches
/// the grouped rows to each parent handle.
fn expand_eager_loader(
    crate_path: &Path,
    struct_ident: &syn::Ident,
    rel: &RelationshipField,
) -> TokenStream2 {
    let field = &rel.ident;
    let target = &rel.target;
    let fk = &rel.fk_column;
    let raw_name = field.to_string();
    let base_name = raw_name.strip_prefix("r#").unwrap_or(&raw_name).to_string();
    let loader_ident = format_ident!("{struct_ident}{}Eager", to_pascal_case(&base_name));
    let method = format_ident!("eager_{base_name}");
    let loader_doc = format!("Eager loader for the `{base_name}` relationship.");

    // Tenant-scoped children are filtered by the parents' own tenant values, so
    // eager loading never widens the tenant boundary established by the parent
    // query. Without a parent tenant column there is no safe value to mirror and
    // loading fails closed.
    let tenant_guard = quote! {
        if let ::core::option::Option::Some(tenant_column) =
            <#target as #crate_path::Model>::TENANT_COLUMN
        {
            let parent_tenant = <#struct_ident as #crate_path::Model>::TENANT_COLUMN
                .ok_or_else(|| {
                    #crate_path::PersistenceError::QueryFailed(
                        ::std::format!(
                            "cannot eagerly load '{}': '{}' is tenant-scoped but '{}' has no tenant column",
                            #base_name,
                            <#target as #crate_path::Model>::TABLE,
                            <#struct_ident as #crate_path::Model>::TABLE,
                        ),
                    )
                })?;
            let mut tenants: ::std::vec::Vec<#crate_path::DbValue> = ::std::vec::Vec::new();
            for parent in parents.iter() {
                if let ::core::option::Option::Some(tenant) =
                    <#struct_ident as #crate_path::Model>::column_value(parent, parent_tenant)
                    && !tenants.contains(&tenant)
                {
                    tenants.push(tenant);
                }
            }
            query = query
                .filter(#crate_path::Condition::column_in(
                    <#target as #crate_path::Model>::TABLE,
                    tenant_column,
                    tenants,
                ))
                .unscoped();
        }
    };

    let body = match rel.kind {
        RelationshipKind::BelongsTo => quote! {
            let keys: ::std::vec::Vec<#crate_path::DbValue> = parents
                .iter()
                .filter_map(|parent| {
                    <#struct_ident as #crate_path::Model>::column_value(parent, #fk)
                })
                .filter(|key| *key != #crate_path::DbValue::Null)
                .collect();
            if keys.is_empty() {
                return ::core::result::Result::Ok(());
            }
            let mut query = <#target as #crate_path::Model>::query().filter(
                #crate_path::Condition::column_in(
                    <#target as #crate_path::Model>::TABLE,
                    <#target as #crate_path::Model>::PRIMARY_KEY,
                    keys,
                ),
            );
            #tenant_guard
            let children = query.get(backend).await?;
            let mut grouped: ::std::vec::Vec<(
                (
                    ::core::option::Option<#crate_path::DbValue>,
                    #crate_path::DbValue,
                ),
                ::std::sync::Arc<#target>,
            )> = ::std::vec::Vec::new();
            for child in children {
                if let ::core::option::Option::Some(key) =
                    <#target as #crate_path::Model>::column_value(
                        &child,
                        <#target as #crate_path::Model>::PRIMARY_KEY,
                    )
                {
                    // Why: group by tenant too, or a child owned by another
                    // tenant can attach to a parent whose key it shares.
                    // Why: the tenant is part of the join key only when both
                    // sides are tenant-scoped. A global target has no tenant to
                    // group by, so including the parent's tenant would make
                    // every lookup miss.
                    let tenant = <#target as #crate_path::Model>::TENANT_COLUMN
                        .filter(|_| {
                            <#struct_ident as #crate_path::Model>::TENANT_COLUMN.is_some()
                        })
                        .and_then(|column| {
                            <#target as #crate_path::Model>::column_value(&child, column)
                        });
                    grouped.push(((tenant, key), ::std::sync::Arc::new(child)));
                }
            }
            for parent in parents.iter_mut() {
                let ::core::option::Option::Some(key) =
                    <#struct_ident as #crate_path::Model>::column_value(parent, #fk)
                else {
                    continue;
                };
                if key == #crate_path::DbValue::Null {
                    continue;
                }
                let tenant = <#struct_ident as #crate_path::Model>::TENANT_COLUMN
                    .filter(|_| {
                        <#target as #crate_path::Model>::TENANT_COLUMN.is_some()
                    })
                    .and_then(|column| {
                        <#struct_ident as #crate_path::Model>::column_value(parent, column)
                    });
                let row = grouped
                    .iter()
                    .find(|entry| entry.0 == (tenant.clone(), key.clone()))
                    .map(|entry| ::std::sync::Arc::clone(&entry.1));
                parent.#field.set_loaded_shared(row);
            }
        },
        RelationshipKind::HasOne => quote! {
            let keys: ::std::vec::Vec<#crate_path::DbValue> = parents
                .iter()
                .filter_map(|parent| {
                    <#struct_ident as #crate_path::Model>::column_value(
                        parent,
                        <#struct_ident as #crate_path::Model>::PRIMARY_KEY,
                    )
                })
                .collect();
            if keys.is_empty() {
                return ::core::result::Result::Ok(());
            }
            let mut query = <#target as #crate_path::Model>::query().filter(
                #crate_path::Condition::column_in(<#target as #crate_path::Model>::TABLE, #fk, keys),
            );
            #tenant_guard
            let children = query.get(backend).await?;
            let mut grouped: ::std::vec::Vec<(
                (
                    ::core::option::Option<#crate_path::DbValue>,
                    #crate_path::DbValue,
                ),
                ::std::sync::Arc<#target>,
            )> = ::std::vec::Vec::new();
            for child in children {
                let ::core::option::Option::Some(key) =
                    <#target as #crate_path::Model>::column_value(&child, #fk)
                else {
                    continue;
                };
                let tenant = <#target as #crate_path::Model>::TENANT_COLUMN
                    .filter(|_| {
                        <#struct_ident as #crate_path::Model>::TENANT_COLUMN.is_some()
                    })
                    .and_then(|column| {
                        <#target as #crate_path::Model>::column_value(&child, column)
                    });
                if !grouped.iter().any(|entry| entry.0 == (tenant.clone(), key.clone())) {
                    grouped.push(((tenant, key), ::std::sync::Arc::new(child)));
                }
            }
            for parent in parents.iter_mut() {
                let ::core::option::Option::Some(key) =
                    <#struct_ident as #crate_path::Model>::column_value(
                        parent,
                        <#struct_ident as #crate_path::Model>::PRIMARY_KEY,
                    )
                else {
                    continue;
                };
                let tenant = <#struct_ident as #crate_path::Model>::TENANT_COLUMN
                    .filter(|_| {
                        <#target as #crate_path::Model>::TENANT_COLUMN.is_some()
                    })
                    .and_then(|column| {
                        <#struct_ident as #crate_path::Model>::column_value(parent, column)
                    });
                let row = grouped
                    .iter()
                    .find(|entry| entry.0 == (tenant.clone(), key.clone()))
                    .map(|entry| ::std::sync::Arc::clone(&entry.1));
                parent.#field.set_loaded_shared(row);
            }
        },
        RelationshipKind::HasMany => quote! {
            let keys: ::std::vec::Vec<#crate_path::DbValue> = parents
                .iter()
                .filter_map(|parent| {
                    <#struct_ident as #crate_path::Model>::column_value(
                        parent,
                        <#struct_ident as #crate_path::Model>::PRIMARY_KEY,
                    )
                })
                .collect();
            if keys.is_empty() {
                return ::core::result::Result::Ok(());
            }
            let mut query = <#target as #crate_path::Model>::query().filter(
                #crate_path::Condition::column_in(<#target as #crate_path::Model>::TABLE, #fk, keys),
            );
            #tenant_guard
            let children = query.get(backend).await?;
            let mut grouped: ::std::vec::Vec<(
                (
                    ::core::option::Option<#crate_path::DbValue>,
                    #crate_path::DbValue,
                ),
                ::std::vec::Vec<#target>,
            )> = ::std::vec::Vec::new();
            for child in children {
                let ::core::option::Option::Some(key) =
                    <#target as #crate_path::Model>::column_value(&child, #fk)
                else {
                    continue;
                };
                let tenant = <#target as #crate_path::Model>::TENANT_COLUMN
                    .filter(|_| {
                        <#struct_ident as #crate_path::Model>::TENANT_COLUMN.is_some()
                    })
                    .and_then(|column| {
                        <#target as #crate_path::Model>::column_value(&child, column)
                    });
                match grouped
                    .iter_mut()
                    .find(|entry| entry.0 == (tenant.clone(), key.clone()))
                {
                    ::core::option::Option::Some(entry) => entry.1.push(child),
                    ::core::option::Option::None => {
                        grouped.push(((tenant, key), ::std::vec![child]));
                    }
                }
            }
            for parent in parents.iter_mut() {
                let ::core::option::Option::Some(key) =
                    <#struct_ident as #crate_path::Model>::column_value(
                        parent,
                        <#struct_ident as #crate_path::Model>::PRIMARY_KEY,
                    )
                else {
                    continue;
                };
                let tenant = <#struct_ident as #crate_path::Model>::TENANT_COLUMN
                    .filter(|_| {
                        <#target as #crate_path::Model>::TENANT_COLUMN.is_some()
                    })
                    .and_then(|column| {
                        <#struct_ident as #crate_path::Model>::column_value(parent, column)
                    });
                match grouped
                    .iter_mut()
                    .find(|entry| entry.0 == (tenant.clone(), key.clone()))
                {
                    ::core::option::Option::Some(entry) => {
                        parent.#field.set_loaded(::core::mem::take(&mut entry.1));
                    }
                    ::core::option::Option::None => {
                        parent.#field.set_loaded(::std::vec::Vec::new());
                    }
                }
            }
        },
    };

    quote! {
        #[doc = #loader_doc]
        pub struct #loader_ident;

        impl #crate_path::EagerLoad<#struct_ident> for #loader_ident
        where
            #struct_ident: ::core::marker::Send,
        {
            fn load<'a, B>(
                &'a self,
                parents: &'a mut [#struct_ident],
                backend: &'a B,
            ) -> impl ::core::future::Future<
                Output = ::core::result::Result<(), #crate_path::PersistenceError>,
            > + ::core::marker::Send + 'a
            where
                B: #crate_path::DatabaseBackend + ?Sized,
            {
                async move {
                    #body
                    ::core::result::Result::Ok(())
                }
            }
        }

        impl #struct_ident {
            #[doc = #loader_doc]
            pub fn #method() -> #loader_ident {
                #loader_ident
            }
        }
    }
}

fn validate_sql_identifier(ident: &str, span: Span, kind: &str) -> syn::Result<()> {
    let mut chars = ident.chars();
    let valid = match chars.next() {
        Some(first) => {
            (first.is_ascii_alphabetic() || first == '_')
                && ident.len() <= 63
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        None => false,
    };
    if valid {
        Ok(())
    } else {
        Err(syn::Error::new(
            span,
            format!("Model {kind} '{ident}' must match ^[a-zA-Z_][a-zA-Z0-9_]{{0,62}}$"),
        ))
    }
}
