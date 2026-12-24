//! Parses the `goldboot.ron` of an uploaded build context into OS elements,
//! and the images they make up.

use anyhow::{Result, anyhow, bail};
use goldboot::config::ConfigPath;
use ron::value::RawValue;

use crate::builder::os::{OsConfig, os_config_from_ron};

/// Read and deserialize the Ron configuration file. Returns the list of OS
/// elements; the file contains no top-level wrapper.
pub fn load(config: &ConfigPath) -> Result<Vec<OsConfig>> {
    let content = std::fs::read_to_string(config.path())?;
    let invalid = |e| anyhow!("invalid {}: {e}", config.path().display());

    // Elements are kept as raw text rather than `ron::Value`, which would
    // discard the struct name the OS type is told apart by. Trimming drops
    // the comments around them too, and the raw text leaves out an
    // `#![enable(..)]` header, which can only list extensions the elements
    // are read with anyway.
    let document = roniker::ron_options()
        .from_str::<&RawValue>(&content)
        .map_err(invalid)?
        .trim();
    if document.get_ron().starts_with('[') {
        // Top-level list of OsConfigs.
        let items: Vec<&RawValue> = document.into_rust().map_err(invalid)?;
        items
            .iter()
            .map(|item| os_config_from_ron(item.trim().get_ron()))
            .collect()
    } else {
        // Single OsConfig.
        Ok(vec![os_config_from_ron(document.get_ron())?])
    }
}

/// An image a config defines.
#[derive(Debug)]
pub struct Image {
    pub name: String,

    /// The elements with the image's name, in the order they appear in the
    /// config. More than one makes it a multiboot image.
    pub elements: Vec<OsConfig>,
}

/// Group the elements of a config into the images they define, in the order
/// each image is first named.
pub fn images(elements: Vec<OsConfig>) -> Result<Vec<Image>> {
    let mut images: Vec<Image> = Vec::new();
    for element in elements {
        let name = element.0.os_image_name().to_string();
        match images.iter_mut().find(|image| image.name == name) {
            Some(image) => image.elements.push(element),
            None => images.push(Image {
                name,
                elements: vec![element],
            }),
        }
    }

    // A name used twice by mistake shouldn't quietly become a multiboot image
    for image in images.iter().filter(|image| image.elements.len() > 1) {
        if let Some(element) = image.elements.iter().find(|e| !e.0.os_alloy()) {
            bail!(
                "{} elements are named '{}', which makes them one multiboot image, but {} can't \
                 be part of one; give each image a name of its own",
                image.elements.len(),
                image.name,
                element.0.os_name()
            );
        }
    }
    Ok(images)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write a config and load the images it defines.
    fn load_images(content: &str) -> Result<Vec<Image>> {
        let dir = tempfile::tempdir()?;
        let config = ConfigPath::in_dir(dir.path());
        std::fs::write(config.path(), content)?;
        images(load(&config)?)
    }

    #[test]
    fn load_multiboot_config() -> Result<()> {
        let images = load_images(
            r#"// Two Alpines side by side
[
    // The first element
    AlpineLinux(
        name: "alpine-alloy",
        minimum_size: "8G",
        hostname: "alpine-one",
    ),
    /* The second element */
    AlpineLinux(
        name: "alpine-alloy",
        minimum_size: "8G",
        hostname: "alpine-two",
        users: [UnixUser(username: "root", password: Plaintext("a)b]c"))],
    ),
]"#,
        )?;

        // Elements with one name are one image
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].name, "alpine-alloy");

        let elements = &images[0].elements;
        assert_eq!(elements.len(), 2);
        for element in elements {
            assert_eq!(element.0.os_name(), "AlpineLinux");
            assert!(element.0.os_alloy());
            assert_eq!(element.0.os_minimum_size(), 8_000_000_000);
        }
        // Only the second element lists its users, and so has a root password
        assert!(elements[0].0.os_validate().is_err());
        assert_eq!(elements[1].0.os_secrets(), ["a)b]c"]);
        elements[1].0.os_validate()?;
        Ok(())
    }

    /// The example configs pass the checks a build starts with.
    #[test]
    fn example_configs_are_valid() -> Result<()> {
        // The config of the README's walkthrough
        let (_, walkthrough) = include_str!("../../../README.md")
            .split_once("```ron\nArchLinux(")
            .expect("the README has an ArchLinux config");
        let (walkthrough, _) = walkthrough.split_once("```").unwrap();

        for (config, elements) in [
            (include_str!("../../../examples/alloy/goldboot.ron"), 2),
            (include_str!("../../../examples/nixos/goldboot.ron"), 1),
            (&format!("ArchLinux({walkthrough}"), 1),
        ] {
            let images = load_images(config)?;
            assert_eq!(images.len(), 1);
            assert_eq!(images[0].elements.len(), elements);
            for element in &images[0].elements {
                element.0.os_validate()?;
            }
        }
        Ok(())
    }

    /// Configs are read with the extensions of `roniker::ron_options()`,
    /// which a header may list again.
    #[test]
    fn enable_header_is_allowed() -> Result<()> {
        let images = load_images(
            r#"#![enable(unwrap_newtypes, implicit_some)]
[AlpineLinux(name: "one"), AlpineLinux(name: "two")]"#,
        )?;
        assert_eq!(images.len(), 2);

        let images = load_images(
            r#"#![enable(unwrap_newtypes)]
AlpineLinux(name: "one", minimum_size: "8G")"#,
        )?;
        assert_eq!(images[0].elements[0].0.os_minimum_size(), 8_000_000_000);
        Ok(())
    }

    #[test]
    fn elements_are_grouped_into_images_by_name() -> Result<()> {
        let images = load_images(
            r#"[
    AlpineLinux(name: "dual", hostname: "one"),
    Debian(name: "debian"),
    AlpineLinux(name: "dual", hostname: "two"),
    AlpineLinux(name: "alpine"),
]"#,
        )?;
        let summary: Vec<(&str, Vec<&str>)> = images
            .iter()
            .map(|image| {
                let elements = image.elements.iter().map(|e| e.0.os_name()).collect();
                (image.name.as_str(), elements)
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("dual", vec!["AlpineLinux", "AlpineLinux"]),
                ("debian", vec!["Debian"]),
                ("alpine", vec!["AlpineLinux"]),
            ]
        );

        // A single element needs no list around it
        let images = load_images(r#"Debian(name: "debian")"#)?;
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].elements.len(), 1);
        Ok(())
    }

    #[test]
    fn shared_names_need_multiboot_elements() {
        let error = load_images(
            r#"[
    AlpineLinux(name: "image"),
    Debian(name: "image"),
]"#,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("Debian can't be part of one"), "{error}");

        // Every element needs a name
        let error = load_images(r#"[AlpineLinux(name: "a"), AlpineLinux()]"#)
            .unwrap_err()
            .to_string();
        assert!(error.contains("has no `name`"), "{error}");
    }
}
