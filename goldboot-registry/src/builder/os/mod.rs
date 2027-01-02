use crate::builder::Builder;
use crate::builder::options::{
    hostname::Hostname, locale::Locale, minimum_size::MinimumSize, netboot::Netboot, ntp::Ntp,
    timezone::Timezone, unix_users::UnixUsers,
};
use crate::builder::prompt::Prompt;
use crate::builder::qemu::{GuestConnection, QemuProcess};
use crate::builder::steps::{PostStep, PreStep};
use anyhow::{Context, Result, bail};
use goldboot_image::ImageArch;
use validator::Validate;

pub mod alma_linux;
pub mod alpine_linux;
pub mod arch_linux;
pub mod centos_stream;
pub mod debian;
pub mod devuan;
pub mod fedora;
pub mod free_bsd;
pub mod gentoo;
pub mod haiku;
pub mod kali;
pub mod oracle_linux;
pub mod rocky_linux;
pub mod tiny_core;
// pub mod goldboot;
pub mod nix;
pub mod open_suse;
pub mod plan9;
pub mod pop_os;
pub mod react_os;
pub mod steam_os;
pub mod ubuntu;
pub mod void_linux;
pub mod windows_10;
pub mod windows_11;

/// Artifacts a builder hands back to the pipeline after its VM work is done.
#[derive(Default)]
pub struct BuildOutput {
    /// Netboot payload collected from the installed system, when the element
    /// has a `netboot` option. The pipeline fills in the machines it's for.
    pub netboot: Option<goldboot_image::NetbootAssets>,
}

/// "Building" is the process of generating an immutable goldboot image from raw
/// configuration data.
pub trait BuildImage {
    /// Build an image.
    fn build(&self, builder: &Builder) -> Result<BuildOutput>;
}

/// The options that Unix systems have in common. Those that an OS doesn't have
/// are at their defaults.
pub struct SystemOptions {
    pub arch: ImageArch,
    pub hostname: Hostname,
    pub users: UnixUsers,
    pub packages: Vec<String>,
    pub timezone: Timezone,
    pub locale: Locale,
    pub ntp: Ntp,
}

/// An OS with the options that Unix systems have in common. `#[Os]` implements
/// it.
pub trait UnixOs {
    fn system(&self) -> SystemOptions;
}

/// Finish the build of an OS whose `install.sh` installs it from the live
/// system: start the agent from the root shell on the screen, run the script,
/// and shut down. Besides `env`, the script is given:
///
/// - `GB_HOSTNAME`
/// - `GB_USERS`: the users to create, as [`UnixUsers::script_lines`]
/// - `GB_PASSWORDS`: root's and their passwords, as
///   [`UnixUsers::chpasswd_lines`] without the last line break
/// - `GB_PACKAGES`: the packages to install, space separated
/// - `GB_KEYBOARD`, `GB_LANG`, `GB_TIMEZONE` and `GB_NTP`
///
/// `live.sh` has steps that the scripts for Linux distributions share.
fn install_from_live_system(
    mut qemu: QemuProcess,
    script: &str,
    system: SystemOptions,
    env: &[(&str, &str)],
) -> Result<BuildOutput> {
    qemu.start_agent()?;
    let mut agent = qemu.agent()?;

    let users = system.users.script_lines();
    let passwords = system.users.chpasswd_lines();
    let packages = system.packages.join(" ");
    let lang = format!("{}.{}", system.locale.language, system.locale.encoding);
    let ntp = system.ntp.0.to_string();
    let mut vars = vec![
        ("GB_HOSTNAME", system.hostname.0.as_str()),
        ("GB_USERS", &users),
        ("GB_PASSWORDS", passwords.trim_end_matches('\n')),
        ("GB_PACKAGES", &packages),
        ("GB_KEYBOARD", &system.locale.keyboard),
        ("GB_LANG", &lang),
        ("GB_TIMEZONE", &system.timezone.0),
        ("GB_NTP", &ntp),
    ];
    vars.extend_from_slice(env);
    agent
        .upload_run(script.as_bytes(), vars)
        .context("Installation failed")?;

    // The free space is the live system's, not the image's
    qemu.shutdown_live(agent, "poweroff")?;
    Ok(BuildOutput::default())
}

/// Combined trait for OS types that can be used as image elements.
pub trait OsTrait: BuildImage + Prompt + Send + Sync {
    fn os_name(&self) -> &'static str;
    /// The name of the image the element is built into (its `name`)
    fn os_image_name(&self) -> &str;
    fn os_set_image_name(&mut self, name: String);
    fn os_alloy(&self) -> bool {
        false
    }
    fn os_minimum_size(&self) -> u64;
    /// CPUs and memory the element's VM asks for (its `cpus` and `memory`)
    fn os_resources(&self) -> Result<crate::builder::resources::VmResources>;
    fn os_arch(&self) -> ImageArch;
    /// Build for another architecture. Does nothing to an OS without an
    /// `arch` option, which only supports one.
    fn os_set_arch(&mut self, arch: ImageArch);
    /// Which machines netboot the image (its `netboot`), if any do
    fn os_netboot(&self) -> Option<&Netboot> {
        None
    }
    /// Check the configuration before a build starts.
    fn os_validate(&self) -> Result<()>;
    /// The values of the element's secrets, in the order they're serialized
    /// (each as a placeholder). Only `goldboot init` gets them written out.
    fn os_secrets(&self) -> Vec<&str> {
        Vec::new()
    }
    /// Pre-steps declared on this OS element. These run on the host before the
    /// VM boots (e.g. rendering templated config files).
    fn pre_steps(&self) -> &[PreStep] {
        &[]
    }
    /// Post-steps declared on this OS element. These run over SSH against the
    /// installed system after the build completes.
    fn post_steps(&self) -> &[PostStep] {
        &[]
    }
    fn serialize_ron(&self, config: &ron::ser::PrettyConfig) -> anyhow::Result<String>;
}

/// Check the options that OSes have in common. `#[Os]` calls this from
/// [`OsTrait::os_validate`], so an OS only has to check the rest of its own.
fn validate_common(
    os: &dyn OsTrait,
    architectures: &[ImageArch],
    minimum_size: &MinimumSize,
    hostname: Option<&Hostname>,
    timezone: Option<&Timezone>,
    locale: Option<&Locale>,
) -> Result<()> {
    let arch = os.os_arch();
    if !architectures.contains(&arch) {
        let supported: Vec<String> = architectures.iter().map(ToString::to_string).collect();
        bail!(
            "arch: goldboot can't build {} for {arch}, only for {}",
            os.os_name(),
            supported.join(" and ")
        );
    }
    minimum_size.validate()?;
    if let Some(hostname) = hostname {
        hostname.validate()?;
    }
    if let Some(timezone) = timezone {
        timezone.validate()?;
    }
    if let Some(locale) = locale {
        locale.validate()?;
    }
    if let Some(netboot) = os.os_netboot() {
        netboot.patterns()?;
    }
    os.os_resources()?;
    Ok(())
}

/// Descriptor registered at link time via `inventory` for each OS type.
pub struct OsDescriptor {
    pub name: &'static str,
    pub architectures: &'static [ImageArch],
    pub default: fn() -> Box<dyn OsTrait>,
    /// Deserialize from a raw RON string (the full `TypeName(...)` form).
    pub deserialize_ron: fn(&str) -> anyhow::Result<Box<dyn OsTrait>>,
}

inventory::collect!(OsDescriptor);

/// Iterate over all registered OS descriptors.
pub fn os_iter() -> impl Iterator<Item = &'static OsDescriptor> {
    inventory::iter::<OsDescriptor>()
}

/// Parse the leading struct-name identifier from a RON string.
/// Returns the identifier before the first `(`, trimmed.
pub fn ron_struct_name(s: &str) -> Option<&str> {
    let name = s.trim().split('(').next()?.trim();
    if name.is_empty() || name.starts_with('{') || name.starts_with('[') {
        None
    } else {
        Some(name)
    }
}

/// Deserialize an `OsConfig` from a raw RON string.
pub fn os_config_from_ron(s: &str) -> anyhow::Result<OsConfig> {
    let name = ron_struct_name(s)
        .ok_or_else(|| anyhow::anyhow!("RON string has no leading struct name"))?;

    let descriptor = os_iter()
        .find(|d| d.name == name)
        .ok_or_else(|| anyhow::anyhow!("unknown OS type: {name}"))?;

    let inner = (descriptor.deserialize_ron)(s)?;

    // Most OS types take a default for every field they're not given, so a
    // missing name has to be caught here
    let image_name = inner.os_image_name();
    if image_name.is_empty() {
        anyhow::bail!(
            "{name} has no `name`: give it the name of its image, e.g. `name: \"my-image\"`"
        );
    }
    goldboot_image::validate_ref_segment(image_name)
        .map_err(|e| anyhow::anyhow!("invalid image name '{image_name}' of {name}: {e}"))?;

    Ok(OsConfig(inner))
}

/// A boxed OS configuration element (replaces `Os` enum).
pub struct OsConfig(pub Box<dyn OsTrait>);

impl std::fmt::Debug for OsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "OsConfig({})", self.0.os_name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every field of these OSes but the image name has a default, including
    /// install media that can be downloaded, so a config can leave out
    /// whatever it doesn't change.
    #[test]
    fn configs_with_only_a_name_take_the_defaults() {
        for name in [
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
        ] {
            match os_config_from_ron(&format!(r#"{name}(name: "image")"#)) {
                Ok(config) => assert_eq!(config.0.os_image_name(), "image"),
                Err(e) => panic!("{name}: {e:#}"),
            }
        }
    }

    /// The names end up in commands, so they're checked before a build.
    #[test]
    fn pacman_packages_are_validated() {
        for name in ["ArchLinux", "SteamOs"] {
            let validate = |packages: &str| {
                os_config_from_ron(&format!(
                    r#"{name}(
                        name: "image",
                        users: [UnixUser(username: "root", password: Plaintext("root"))],
                        packages: {packages},
                    )"#
                ))
                .unwrap()
                .0
                .os_validate()
            };
            for packages in ["None", "[]", r#"["htop"]"#, r#"Some(["htop"])"#] {
                if let Err(e) = validate(packages) {
                    panic!("{name} with {packages}: {e:#}");
                }
            }
            let e = validate(r#"["htop; reboot"]"#).unwrap_err();
            assert!(e.to_string().contains("not a pacman package"), "{e:#}");

            assert!(validate(r#"[], aur: ["yay"]"#).is_ok());
            // Unlike pacman's, these have no repository
            for bad in ["yay; reboot", "aur/yay"] {
                let e = validate(&format!(r#"[], aur: ["{bad}"]"#)).unwrap_err();
                assert!(e.to_string().contains("not an AUR package"), "{e:#}");
            }
        }
    }

    /// `goldboot init` only asks for options that have a value by default.
    #[test]
    fn pacman_packages_are_asked_for() {
        use crate::builder::prompt::Prompter;

        /// Accepts every default, and names a package when asked for one.
        #[derive(Default)]
        struct Packager(Vec<&'static str>, Vec<&'static str>);
        impl Prompter for Packager {
            fn input(&mut self, prompt: &str, default: Option<&str>, _: bool) -> Result<String> {
                if prompt.starts_with("Pacman package") {
                    return Ok(self.0.pop().unwrap_or_default().to_string());
                }
                if prompt.starts_with("AUR package") {
                    return Ok(self.1.pop().unwrap_or_default().to_string());
                }
                Ok(default.unwrap_or("https://example.com").to_string())
            }
            fn password(&mut self, _: &str, _: bool) -> Result<String> {
                Ok("root".to_string())
            }
            fn confirm(&mut self, _: &str, default: bool) -> Result<bool> {
                Ok(default)
            }
            fn select(&mut self, _: &str, _: &[String], default: usize) -> Result<usize> {
                Ok(default)
            }
            fn notify(&mut self, _: &str) {}
        }

        for name in ["ArchLinux", "SteamOs"] {
            let mut os = (os_iter().find(|d| d.name == name).unwrap().default)();
            os.prompt(&mut Packager(vec!["", "htop"], vec!["", "yay"]))
                .unwrap();
            let ron = os
                .serialize_ron(&ron::ser::PrettyConfig::default())
                .unwrap();
            assert!(ron.contains("\"htop\"") && ron.contains("\"yay\""), "{ron}");
        }
    }

    /// Mistakes in the options every OS has are reported when a build is
    /// submitted, not by a panic or an installer that gives up.
    #[test]
    fn common_options_are_validated() {
        let validate = |os: &str, options: &str| {
            os_config_from_ron(&format!(
                r#"{os}(
                    name: "image",
                    users: [UnixUser(username: "root", password: Plaintext("root"))],
                    {options}
                )"#
            ))
            .unwrap()
            .0
            .os_validate()
        };
        for os in ["AlpineLinux", "RockyLinux"] {
            for good in [
                "",
                r#"arch: Arm64, minimum_size: "20 GiB", hostname: "web", timezone: "Asia/Tokyo""#,
            ] {
                validate(os, good).unwrap();
            }
            for (bad, message) in [
                ("arch: S390x", "only for"),
                (r#"minimum_size: "5 bananas""#, "'5 bananas'"),
                (r#"hostname: "my host""#, "'my host'"),
                (r#"timezone: "Europe/Berln""#, "'Europe/Berln'"),
                ("cpus: 0", "at least one CPU"),
                (r#"memory: "lots""#, "'lots'"),
            ] {
                let e = validate(os, bad).unwrap_err();
                assert!(e.to_string().contains(message), "{os}, {bad}: {e:#}");
            }
        }
    }

    /// `chpasswd -c` hashes everything it's given with the same salt.
    #[test]
    fn live_scripts_set_one_password_at_a_time() {
        let run = |status: &str| {
            let script = format!(
                r#"set -eu
                {}
                in_target() {{ echo "$*: $(cat)"; return {status}; }}
                set_passwords -c SHA512
                echo done"#,
                include_str!("live.sh")
            );
            let output = std::process::Command::new("sh")
                .args(["-c", &script])
                .env("GB_PASSWORDS", "root:it's $HOME \\ r00t\neve: a:b ")
                .output()
                .unwrap();
            String::from_utf8(output.stdout).unwrap()
        };
        assert_eq!(
            run("0"),
            "chpasswd -c SHA512: root:it's $HOME \\ r00t\n\
             chpasswd -c SHA512: eve: a:b \n\
             done\n"
        );
        // Ends the script
        assert_eq!(
            run("1"),
            "chpasswd -c SHA512: root:it's $HOME \\ r00t\n"
        );
    }

    #[test]
    fn configs_need_a_valid_image_name() {
        let e = os_config_from_ron("AlpineLinux()").unwrap_err();
        assert!(e.to_string().contains("has no `name`"), "{e:#}");

        let e = os_config_from_ron(r#"AlpineLinux(name: "a/b")"#).unwrap_err();
        assert!(e.to_string().contains("invalid image name"), "{e:#}");
    }
}
