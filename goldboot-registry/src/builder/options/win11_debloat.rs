use crate::builder::{
    prompt::{Prompt, Prompter},
    windows::powershell_string,
};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use tracing::debug;

/// Options for running Win11Debloat during the build.
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault)]
#[serde(default)]
pub struct Win11Debloat {
    /// Win11Debloat parameters (e.g. `["-RunDefaults", "-DisableBing"]`).
    /// `-Silent` and `-Sysprep` are always added, so the changes apply to
    /// every user rather than the account that runs the build.
    /// `-RunDefaults` and `-RunDefaultsLite` apply Win11Debloat's defaults
    /// except for the system restore point, which an image doesn't need.
    #[default(vec!["-RunDefaults".to_string()])]
    pub parameters: Vec<String>,
}

/// Win11Debloat's default settings (`Config/DefaultSettings.json`) without
/// `CreateRestorePoint`. `-RunDefaults` would load them along with the
/// restore point, which can't be left out of it, takes minutes in the build
/// VM, and fails the run when it times out. Settings that don't apply to the
/// installed build are skipped by Win11Debloat.
const DEBLOAT_DEFAULT_SETTINGS: [&str; 14] = [
    "-DisableTelemetry",
    "-DisableSuggestions",
    "-DisableEdgeAds",
    "-DisableLockscreenTips",
    "-DisableBing",
    "-DisableStoreSearchSuggestions",
    "-DisableCopilot",
    "-DisableRecall",
    "-DisableAISvcAutoStart",
    "-DisableWidgets",
    "-HideChat",
    "-ShowKnownFileExt",
    "-Hide3dObjects",
    "-DisableModernStandbyNetworking",
];

impl Prompt for Win11Debloat {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        let parameters = prompter.input(
            "Win11Debloat parameters",
            Some(&self.parameters.join(" ")),
            false,
        )?;
        self.parameters = parameters.split_whitespace().map(String::from).collect();
        Ok(())
    }
}

/// Where the build has Win11Debloat write its log.
pub const DEBLOAT_LOG_DIR: &str = r"C:\Windows\Temp\goldboot-debloat";

impl Win11Debloat {
    /// The command that downloads and runs the latest Win11Debloat.
    pub fn command(&self) -> Result<String> {
        let mut parameters = vec![
            "-Silent".to_string(),
            "-Sysprep".to_string(),
            format!("-LogPath '{DEBLOAT_LOG_DIR}'"),
            // The backup would only be left in the build account's profile
            "-SkipRegistryBackup".to_string(),
        ];
        fn add_switch(parameters: &mut Vec<String>, switch: &str) {
            if !parameters.iter().any(|p| p.eq_ignore_ascii_case(switch)) {
                parameters.push(switch.to_string());
            }
        }
        for parameter in &self.parameters {
            if parameter.contains('"') {
                bail!("Win11Debloat parameter {parameter} can't contain double quotes");
            }
            if parameter.starts_with('-') {
                if !parameter[1..].chars().all(|c| c.is_ascii_alphanumeric()) {
                    bail!("Invalid Win11Debloat parameter: {parameter}");
                }
                // The build reads the log to check the result
                if parameter.eq_ignore_ascii_case("-LogPath") {
                    bail!("Win11Debloat's -LogPath is set by the build");
                }
                if parameter.eq_ignore_ascii_case("-CreateRestorePoint") {
                    bail!("Win11Debloat's -CreateRestorePoint isn't supported in images");
                }
                let lite = parameter.eq_ignore_ascii_case("-RunDefaultsLite");
                if lite || parameter.eq_ignore_ascii_case("-RunDefaults") {
                    if !lite {
                        // Apps defaults to the "Default" selection
                        add_switch(&mut parameters, "-RemoveApps");
                    }
                    for setting in DEBLOAT_DEFAULT_SETTINGS {
                        add_switch(&mut parameters, setting);
                    }
                } else {
                    add_switch(&mut parameters, parameter);
                }
            } else {
                // A parameter's value
                parameters.push(powershell_string(parameter));
            }
        }

        Ok(format!(
            "powershell -NoProfile -ExecutionPolicy Bypass -Command \"& ([scriptblock]::Create((irm 'https://debloat.raphi.re/'))) {}\"",
            parameters.join(" ")
        ))
    }

    /// Check Win11Debloat's log for the outcome. It runs in a window of its
    /// own, and exits successfully even when some changes failed.
    pub fn check_log(log: &str) -> Result<()> {
        for line in log.lines() {
            debug!("(Win11Debloat) {line}");
        }
        for failure in ["app removal(s) failed", "feature change(s) failed"] {
            if let Some(line) = log.lines().find(|line| line.contains(failure)) {
                bail!("Win11Debloat: {}", line.trim());
            }
        }
        if !log.contains("Script completed!") {
            bail!("Win11Debloat didn't finish; see its log above");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debloat_command() -> Result<()> {
        let default = Win11Debloat::default().command()?;
        assert!(default.contains(
            r#"(irm 'https://debloat.raphi.re/'))) -Silent -Sysprep -LogPath 'C:\Windows\Temp\goldboot-debloat' -SkipRegistryBackup -RemoveApps -DisableTelemetry "#
        ));
        assert!(default.ends_with(" -DisableModernStandbyNetworking\""));
        assert!(!default.contains("RunDefaults"));
        assert!(!default.contains("RestorePoint"));

        // Defaults that are also given separately are only passed once
        let debloat = Win11Debloat {
            parameters: vec![
                "-DisableBing".into(),
                "-RunDefaultsLite".into(),
                "-EnableDarkMode".into(),
            ],
        };
        let command = debloat.command()?;
        assert_eq!(command.matches("-DisableBing").count(), 1);
        assert!(!command.contains("-RemoveApps"));
        assert!(command.ends_with(" -DisableModernStandbyNetworking -EnableDarkMode\""));

        let debloat = Win11Debloat {
            parameters: vec![
                "-silent".into(),
                "-RemoveApps".into(),
                "-Apps".into(),
                "Microsoft.OneDrive,It's%Odd".into(),
            ],
        };
        assert!(
            debloat
                .command()?
                .ends_with("-RemoveApps -Apps 'Microsoft.OneDrive,It''s%%Odd'\"")
        );

        for bad in [
            "-Run\"Defaults",
            "-Run Defaults",
            "a\"b",
            "-logpath",
            "-CreateRestorePoint",
        ] {
            let debloat = Win11Debloat {
                parameters: vec![bad.into()],
            };
            assert!(debloat.command().is_err(), "{bad} accepted");
        }
        Ok(())
    }

    #[test]
    fn debloat_log() {
        let done =
            "> Applying changes...\r\nScript completed! Please check above for any errors.\r\n";
        assert!(Win11Debloat::check_log(done).is_ok());
        assert!(Win11Debloat::check_log("> Applying changes...\r\n").is_err());
        assert!(
            Win11Debloat::check_log(&format!(
                "WARNING: 2 app removal(s) failed. See output above for details.\r\n{done}"
            ))
            .is_err()
        );
    }
}
