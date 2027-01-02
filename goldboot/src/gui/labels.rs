//! The labels of an image: its architecture, and the OS of each of its
//! elements, each in a color of its own.

use super::{Label, format};
use goldboot_image::ImageArch;
use slint::Color;

fn label(text: &str, [r, g, b]: [u8; 3]) -> Label {
    Label {
        text: text.into(),
        color: Color::from_rgb_u8(r, g, b),
    }
}

fn arch_color(arch: &ImageArch) -> [u8; 3] {
    match arch {
        ImageArch::Amd64 => [0x60, 0xb4, 0xff],
        ImageArch::Arm64 => [0x4f, 0xd1, 0xc5],
        ImageArch::I386 => [0xb3, 0x9d, 0xdb],
        ImageArch::Mips => [0xff, 0xb7, 0x4d],
        ImageArch::Mips64 => [0xff, 0x8a, 0x65],
        ImageArch::S390x => [0xf4, 0x8f, 0xb1],
    }
}

pub fn arch(arch: &ImageArch) -> Label {
    label(format::arch(arch), arch_color(arch))
}

/// How many hues OS colors come in
const HUES: u32 = 24;

/// The saturation and lightness OS colors come in: vivid, muted, and pale
const TONES: [(f32, f32); 3] = [(0.80, 0.66), (0.42, 0.60), (0.90, 0.83)];

/// Where the hash of an OS type starts. With this one, no two of the OS
/// types there were when it was chosen share a color, and those of the same
/// tone are at least two hues apart.
const SEED: u32 = 0x9fbd_44d2;

/// The hue and tone of an OS type (e.g. `AlpineLinux`): which of [`HUES`]
/// and which of [`TONES`]. They only depend on its name, so an OS keeps its
/// color whatever other ones there are. Don't change how they're derived.
fn os_slot(os: &str) -> (u32, usize) {
    // FNV-1a, which unlike the standard library's hashes stays the same
    let hash = os.bytes().fold(SEED, |hash, byte| {
        (hash ^ byte as u32).wrapping_mul(0x0100_0193)
    });
    (hash % HUES, (hash / HUES) as usize % TONES.len())
}

fn hsl(hue: f32, saturation: f32, lightness: f32) -> [u8; 3] {
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let channel = |offset: f32| {
        let k = (offset + hue / 30.0) % 12.0;
        let value = lightness - chroma / 2.0 * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0);
        (value * 255.0).round() as u8
    };
    [channel(0.0), channel(8.0), channel(4.0)]
}

fn os_color(os: &str) -> [u8; 3] {
    let (hue, tone) = os_slot(os);
    let (saturation, lightness) = TONES[tone];
    hsl(hue as f32 * 360.0 / HUES as f32, saturation, lightness)
}

/// The label of an element's OS type.
pub fn os(os: &str) -> Label {
    label(os, os_color(os))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// The OS types the registry builds
    const OS_TYPES: [&str; 24] = [
        "AlmaLinux",
        "AlpineLinux",
        "ArchLinux",
        "CentosStream",
        "Debian",
        "Devuan",
        "Fedora",
        "FreeBsd",
        "Gentoo",
        "Haiku",
        "Kali",
        "NixOs",
        "OpenSuse",
        "OracleLinux",
        "Plan9",
        "PopOs",
        "ReactOs",
        "RockyLinux",
        "SteamOs",
        "TinyCore",
        "Ubuntu",
        "VoidLinux",
        "Windows10",
        "Windows11",
    ];

    #[test]
    fn hsl_makes_the_colors_it_should() {
        assert_eq!(hsl(0.0, 1.0, 0.5), [255, 0, 0]);
        assert_eq!(hsl(120.0, 1.0, 0.5), [0, 255, 0]);
        assert_eq!(hsl(240.0, 1.0, 0.5), [0, 0, 255]);
        assert_eq!(hsl(60.0, 1.0, 0.75), [255, 255, 128]);
        assert_eq!(hsl(200.0, 0.0, 0.4), [102, 102, 102]);
    }

    #[test]
    fn every_os_has_a_color_of_its_own() {
        let mut slots = HashMap::new();
        for os in OS_TYPES {
            let (hue, tone) = os_slot(os);
            for (other, (other_hue, other_tone)) in &slots {
                let apart = hue.abs_diff(*other_hue);
                let apart = apart.min(HUES - apart);
                assert!(tone != *other_tone || apart >= 2, "{os} looks like {other}");
            }
            slots.insert(os, (hue, tone));
        }
        let colors: std::collections::HashSet<_> = OS_TYPES.map(os_color).into_iter().collect();
        assert_eq!(colors.len(), OS_TYPES.len());
    }

    /// An image's labels look the same for as long as it's around.
    #[test]
    fn colors_never_change() {
        assert_eq!(os_slot("AlpineLinux"), (9, 2));
        assert_eq!(os_slot("Windows11"), (1, 2));
        assert_eq!(os_color("Debian"), [173, 251, 231]);
        assert_eq!(os_color("Plan9"), [99, 99, 238]);
        assert_eq!(arch_color(&ImageArch::Amd64), [0x60, 0xb4, 0xff]);
    }
}
