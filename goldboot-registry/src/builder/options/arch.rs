use crate::builder::prompt::Prompt;
use goldboot_image::ImageArch;
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;

/// The CPU architecture the image is built for.
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
pub struct Arch(#[default(ImageArch::Amd64)] pub ImageArch);

/// `goldboot init` asks for the architecture before the OS, and only offers what
/// the OS supports.
impl Prompt for Arch {}
