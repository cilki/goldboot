use darling::FromMeta;
use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{self, parse_macro_input};

/// Automatically implement "Prompt" for all fields in a struct.
#[proc_macro_derive(Prompt)]
pub fn prompt(input: TokenStream) -> TokenStream {
    let ast = syn::parse(input).unwrap();
    impl_prompt(&ast)
}

fn impl_prompt(ast: &syn::DeriveInput) -> TokenStream {
    let name = &ast.ident;

    let fields_to_prompt: Vec<_> = match &ast.data {
        syn::Data::Struct(data) => match &data.fields {
            syn::Fields::Named(fields) => fields
                .named
                .iter()
                .filter_map(|f| {
                    // Skip fields with #[serde(flatten)]
                    let is_flattened = f.attrs.iter().any(|attr| {
                        attr.path().is_ident("serde")
                            && attr
                                .parse_args::<syn::Ident>()
                                .map(|i| i == "flatten")
                                .unwrap_or(false)
                    });

                    if is_flattened {
                        None
                    } else {
                        Some((f.ident.clone().unwrap(), f.ty.clone()))
                    }
                })
                .collect(),
            _ => panic!("Prompt derive only works on structs with named fields"),
        },
        _ => panic!("Prompt derive only works on structs"),
    };

    let prompt_calls = fields_to_prompt.iter().map(|(field, ty)| {
        // Check if the type is an Option
        if is_option_type(ty) {
            quote! {
                if let Some(ref mut value) = self.#field {
                    value.prompt(prompter)?;
                }
            }
        } else {
            quote! {
                self.#field.prompt(prompter)?;
            }
        }
    });

    let syntax = quote! {
        impl crate::builder::prompt::Prompt for #name {
            fn prompt(
                &mut self,
                prompter: &mut dyn crate::builder::prompt::Prompter,
            ) -> anyhow::Result<()> {
                #(#prompt_calls)*
                Ok(())
            }
        }
    };
    syntax.into()
}

fn is_option_type(ty: &syn::Type) -> bool {
    type_name_is(ty, "Option")
}

/// Whether the last segment of a type's path is `name`.
fn type_name_is(ty: &syn::Type, name: &str) -> bool {
    if let syn::Type::Path(type_path) = ty
        && let Some(segment) = type_path.path.segments.last()
    {
        return segment.ident == name;
    }
    false
}

/// A newtype wrapper around Vec<syn::Path> so darling can parse the list.
#[derive(Debug)]
struct ArchList(Vec<syn::Path>);

impl darling::FromMeta for ArchList {
    fn from_list(items: &[darling::ast::NestedMeta]) -> darling::Result<Self> {
        let paths = items
            .iter()
            .map(|item| match item {
                darling::ast::NestedMeta::Meta(syn::Meta::Path(p)) => Ok(p.clone()),
                _ => Err(darling::Error::unexpected_type("expected identifier")),
            })
            .collect::<darling::Result<Vec<_>>>()?;
        Ok(ArchList(paths))
    }
}

/// Arguments parsed from `#[Os(architectures(Amd64, Arm64), alloy)]`
#[derive(Debug, FromMeta)]
struct OsArgs {
    architectures: ArchList,
    /// Whether this OS can participate in multiboot ("alloy") images.
    #[darling(default)]
    alloy: bool,
}

/// OS registration attribute macro.
///
/// Usage: `#[goldboot_macros::Os(architectures = [Amd64, Arm64])]`
///
/// The struct must have a `name: ImageName` field.
///
/// Generates:
/// - `impl OsTrait for StructName { ... }`
/// - `inventory::submit! { OsDescriptor { ... } }`
#[allow(non_snake_case)]
#[proc_macro_attribute]
pub fn Os(args: TokenStream, input: TokenStream) -> TokenStream {
    let attr_args = match darling::ast::NestedMeta::parse_meta_list(args.into()) {
        Ok(v) => v,
        Err(e) => return TokenStream::from(darling::Error::from(e).write_errors()),
    };

    let os_args = match OsArgs::from_list(&attr_args) {
        Ok(v) => v,
        Err(e) => return TokenStream::from(e.write_errors()),
    };

    let input = parse_macro_input!(input as syn::DeriveInput);
    let name = &input.ident;
    let name_str = name.to_string();

    // Whether the struct has a named field with the given name.
    let has_named_field = |name: &str| match &input.data {
        syn::Data::Struct(data) => match &data.fields {
            syn::Fields::Named(fields) => fields
                .named
                .iter()
                .any(|f| f.ident.as_ref().map(|i| i == name).unwrap_or(false)),
            _ => false,
        },
        _ => false,
    };
    let has_arch_field = has_named_field("arch");
    let has_minimum_size_field = has_named_field("minimum_size");
    let has_cpus_field = has_named_field("cpus");
    let has_memory_field = has_named_field("memory");
    let has_pre_steps_field = has_named_field("pre_steps");
    let has_post_steps_field = has_named_field("post_steps");

    // Fields holding user accounts, whose passwords are secrets
    let unix_users_fields: Vec<syn::Ident> = match &input.data {
        syn::Data::Struct(syn::DataStruct {
            fields: syn::Fields::Named(fields),
            ..
        }) => fields
            .named
            .iter()
            .filter(|f| type_name_is(&f.ty, "UnixUsers"))
            .filter_map(|f| f.ident.clone())
            .collect(),
        _ => Vec::new(),
    };

    let arch_impls: Vec<TokenStream2> = os_args
        .architectures
        .0
        .iter()
        .map(|p| {
            quote! { goldboot_image::ImageArch::#p }
        })
        .collect();

    let os_arch_impl = if has_arch_field {
        quote! {
            fn os_arch(&self) -> goldboot_image::ImageArch {
                self.arch.0
            }

            fn os_set_arch(&mut self, arch: goldboot_image::ImageArch) {
                self.arch.0 = arch;
            }
        }
    } else {
        // Use first architecture as default
        let first_arch = &arch_impls[0];
        quote! {
            fn os_arch(&self) -> goldboot_image::ImageArch {
                #first_arch
            }

            fn os_set_arch(&mut self, _arch: goldboot_image::ImageArch) {}
        }
    };

    let os_minimum_size_impl = if has_minimum_size_field {
        quote! {
            fn os_minimum_size(&self) -> u64 {
                self.minimum_size.clone().into()
            }
        }
    } else {
        quote! {
            fn os_minimum_size(&self) -> u64 {
                0
            }
        }
    };

    let cpus = if has_cpus_field {
        quote! { &self.cpus }
    } else {
        quote! { &crate::builder::options::vm::Cpus::default() }
    };
    let memory = if has_memory_field {
        quote! { &self.memory }
    } else {
        quote! { &crate::builder::options::vm::Memory::default() }
    };
    let os_resources_impl = quote! {
        fn os_resources(&self) -> anyhow::Result<crate::builder::resources::VmResources> {
            crate::builder::resources::VmResources::requested(#cpus, #memory)
        }
    };

    let pre_steps_impl = if has_pre_steps_field {
        quote! {
            fn pre_steps(&self) -> &[crate::builder::steps::PreStep] {
                &self.pre_steps
            }
        }
    } else {
        quote! {}
    };

    let post_steps_impl = if has_post_steps_field {
        quote! {
            fn post_steps(&self) -> &[crate::builder::steps::PostStep] {
                &self.post_steps
            }
        }
    } else {
        quote! {}
    };

    let os_alloy_impl = if os_args.alloy {
        quote! {
            fn os_alloy(&self) -> bool {
                true
            }
        }
    } else {
        quote! {}
    };

    let os_secrets_impl = if unix_users_fields.is_empty() {
        quote! {}
    } else {
        quote! {
            fn os_secrets(&self) -> Vec<&str> {
                let mut secrets = Vec::new();
                #(secrets.extend(self.#unix_users_fields.secrets());)*
                secrets
            }
        }
    };

    let expanded = quote! {
        #input

        impl crate::builder::os::OsTrait for #name {
            fn os_name(&self) -> &'static str {
                #name_str
            }

            fn os_image_name(&self) -> &str {
                &self.name.0
            }

            fn os_set_image_name(&mut self, name: String) {
                self.name.0 = name;
            }

            fn os_validate(&self) -> anyhow::Result<()> {
                validator::Validate::validate(self)
                    .map_err(|errors| anyhow::anyhow!("{errors}"))
            }

            #os_secrets_impl

            fn os_architectures(&self) -> &'static [goldboot_image::ImageArch] {
                &[#(#arch_impls),*]
            }

            #os_arch_impl

            #os_minimum_size_impl

            #os_resources_impl

            #pre_steps_impl

            #post_steps_impl

            #os_alloy_impl

            fn serialize_ron(&self, config: &ron::ser::PrettyConfig) -> anyhow::Result<String> {
                Ok(roniker::ron_options().to_string_pretty(self, config.clone())?)
            }
        }

        inventory::submit! {
            crate::builder::os::OsDescriptor {
                name: #name_str,
                architectures: &[#(#arch_impls),*],
                default: || Box::new(#name::default()),
                deserialize_ron: |s| Ok(Box::new(roniker::ron_options().from_str::<#name>(s)?)),
            }
        }
    };

    expanded.into()
}
