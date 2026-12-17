use std::fmt::Display;

use crate::builder::prompt::Prompt;
use serde::{Deserialize, Serialize};
use validator::Validate;

/// The name of the image an element is built into. Elements of a config that
/// share a name are combined into one multiboot image.
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq, Eq)]
pub struct ImageName(pub String);

impl Display for ImageName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl Validate for ImageName {
    fn validate(&self) -> std::result::Result<(), validator::ValidationErrors> {
        match goldboot_image::validate_ref_segment(&self.0) {
            Ok(()) => Ok(()),
            Err(_) => {
                let mut errors = validator::ValidationErrors::new();
                errors.add(
                    "name",
                    validator::ValidationError::new(
                        "Image name must be 1-64 letters, digits, '.', '-' or '_'",
                    ),
                );
                Err(errors)
            }
        }
    }
}

// `goldboot init` asks for the name itself, once for the whole image
impl Prompt for ImageName {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_the_rules_of_image_references() {
        for name in ["alpine", "web-01", "Windows_11", "v1.2"] {
            assert!(ImageName(name.to_string()).validate().is_ok(), "{name}");
        }
        for name in ["", ".", "..", "a/b", "a b", &"a".repeat(65)] {
            assert!(ImageName(name.to_string()).validate().is_err(), "{name}");
        }
    }
}
