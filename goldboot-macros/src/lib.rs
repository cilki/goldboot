use darling::{FromMeta, util::PathList};
use proc_macro::TokenStream;
use quote::quote;
use syn::{self, parse_macro_input};

/// Automatically implement "Prompt": a struct prompts for each of its fields,
/// and an enum has the user pick one of its variants, which are labelled by
/// their `Display` form and can't have fields. The enum's question is given
/// as `#[prompt("Choose a release")]`, and its default is the first variant.
#[proc_macro_derive(Prompt, attributes(prompt))]
pub fn prompt(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as syn::DeriveInput);
    let name = &input.ident;
    let body = match prompt_body(&input) {
        Ok(body) => body,
        Err(e) => return e.into_compile_error().into(),
    };

    quote! {
        impl crate::builder::prompt::Prompt for #name {
            fn prompt(
                &mut self,
                prompter: &mut dyn crate::builder::prompt::Prompter,
            ) -> anyhow::Result<()> {
                #body
                Ok(())
            }
        }
    }
    .into()
}

fn prompt_body(input: &syn::DeriveInput) -> syn::Result<impl quote::ToTokens> {
    let syn::Data::Enum(data) = &input.data else {
        let fields = named_fields(input)?.iter().map(|f| &f.ident);
        return Ok(quote! { #(self.#fields.prompt(prompter)?;)* });
    };
    let question: syn::LitStr = input
        .attrs
        .iter()
        .find(|a| a.path().is_ident("prompt"))
        .ok_or_else(|| syn::Error::new_spanned(&input.ident, "expected #[prompt(\"...\")]"))?
        .parse_args()?;
    let variants = data.variants.iter().map(|v| &v.ident);
    Ok(quote! {
        *self = crate::builder::prompt::select_from(prompter, #question, &[#(Self::#variants),*])?;
    })
}

type Fields = syn::punctuated::Punctuated<syn::Field, syn::Token![,]>;

/// The fields of a struct that has named ones, which the macros here need.
fn named_fields(input: &syn::DeriveInput) -> syn::Result<&Fields> {
    match &input.data {
        syn::Data::Struct(syn::DataStruct {
            fields: syn::Fields::Named(fields),
            ..
        }) => Ok(&fields.named),
        _ => Err(syn::Error::new_spanned(
            &input.ident,
            "expected a struct with named fields",
        )),
    }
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

/// Arguments parsed from `#[Os(architectures(Amd64, Arm64), alloy)]`
#[derive(Debug, FromMeta)]
struct OsArgs {
    architectures: PathList,
    /// Whether this OS can participate in multiboot ("alloy") images.
    #[darling(default)]
    alloy: bool,
}

/// OS registration attribute macro.
///
/// Usage: `#[goldboot_macros::Os(architectures(Amd64, Arm64))]`
///
/// The struct must have the fields `name: ImageName`, `minimum_size:
/// MinimumSize`, `cpus: Cpus` and `memory: Memory`. They're checked before a
/// build starts, as are `arch: Arch`, `hostname: Hostname` and `netboot:
/// Option<Netboot>` if it has them. `timezone: Timezone` and `locale: Locale` are
/// too if its `users` are `UnixUsers`: other OSes have names of their own.
///
/// Generates:
/// - `impl OsTrait for StructName { ... }`
/// - `impl UnixOs for StructName { ... }` if its `users` are `UnixUsers`, which
///   takes `hostname` and `packages` too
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

    let fields = match named_fields(&input) {
        Ok(fields) => fields,
        Err(e) => return e.into_compile_error().into(),
    };
    let has_field = |name: &str| fields.iter().any(|f| f.ident.as_ref().unwrap() == name);

    // Fields holding user accounts, whose passwords are secrets
    let unix_users_fields: Vec<_> = fields
        .iter()
        .filter(|f| type_name_is(&f.ty, "UnixUsers"))
        .map(|f| &f.ident)
        .collect();

    let architectures: Vec<_> = os_args
        .architectures
        .iter()
        .map(|p| quote! { goldboot_image::ImageArch::#p })
        .collect();

    let hostname = if has_field("hostname") {
        quote! { Some(&self.hostname) }
    } else {
        quote! { None }
    };

    let [timezone, locale] = ["timezone", "locale"].map(|setting| {
        if has_field(setting) && !unix_users_fields.is_empty() {
            let field = quote::format_ident!("{setting}");
            quote! { Some(&self.#field) }
        } else {
            quote! { None }
        }
    });

    let os_arch_impl = if has_field("arch") {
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
        let first_arch = &architectures[0];
        quote! {
            fn os_arch(&self) -> goldboot_image::ImageArch {
                #first_arch
            }

            fn os_set_arch(&mut self, _arch: goldboot_image::ImageArch) {}
        }
    };

    let os_netboot_impl = if has_field("netboot") {
        quote! {
            fn os_netboot(&self) -> Option<&crate::builder::options::netboot::Netboot> {
                self.netboot.as_ref()
            }
        }
    } else {
        quote! {}
    };

    let pre_steps_impl = if has_field("pre_steps") {
        quote! {
            fn pre_steps(&self) -> &[crate::builder::steps::PreStep] {
                &self.pre_steps
            }
        }
    } else {
        quote! {}
    };

    let post_steps_impl = if has_field("post_steps") {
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

    let unix_os_impl = if unix_users_fields.is_empty() {
        quote! {}
    } else {
        let settings = ["timezone", "locale", "ntp"].map(|setting| {
            let field = quote::format_ident!("{setting}");
            if has_field(setting) {
                quote! { #field: self.#field.clone() }
            } else {
                quote! { #field: Default::default() }
            }
        });
        quote! {
            impl crate::builder::os::UnixOs for #name {
                fn system(&self) -> crate::builder::os::SystemOptions {
                    crate::builder::os::SystemOptions {
                        arch: crate::builder::os::OsTrait::os_arch(self),
                        hostname: self.hostname.clone(),
                        users: self.users.clone(),
                        packages: self.packages.iter().flat_map(|p| p.0.clone()).collect(),
                        #(#settings,)*
                    }
                }
            }
        }
    };

    let expanded = quote! {
        #input

        #unix_os_impl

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
                crate::builder::os::validate_common(
                    self,
                    &[#(#architectures),*],
                    &self.minimum_size,
                    #hostname,
                    #timezone,
                    #locale,
                )?;
                validator::Validate::validate(self)
                    .map_err(|errors| anyhow::anyhow!("{errors}"))
            }

            #os_secrets_impl

            #os_arch_impl

            fn os_minimum_size(&self) -> u64 {
                self.minimum_size.clone().into()
            }

            fn os_resources(&self) -> anyhow::Result<crate::builder::resources::VmResources> {
                crate::builder::resources::VmResources::requested(&self.cpus, &self.memory)
            }

            #os_netboot_impl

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
                architectures: &[#(#architectures),*],
                default: || Box::new(#name::default()),
                deserialize_ron: |s| Ok(Box::new(roniker::ron_options().from_str::<#name>(s)?)),
            }
        }
    };

    expanded.into()
}
