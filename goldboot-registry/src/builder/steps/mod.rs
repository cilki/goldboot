//! Build steps that run around the image build. A `PreStep` runs on the
//! registry host before the VM boots and may freely modify the build's
//! context directory (the registry's own copy of the uploaded directory).
//! A `PostStep` runs against the booted VM over SSH after the install
//! completes. The paths they're given are relative to the directory of the
//! config.

use std::collections::HashMap;
use std::path::Path;

use crate::builder::prompt::Prompt;
use crate::builder::{qemu::GuestConnection, session::BuildSession, ssh::SshConnection};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::info;

pub mod ansible;

/// A `PreStep` runs on the registry host before the VM boots. It receives the
/// build's context directory and may modify it in place, e.g. to render
/// templated config files.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub enum PreStep {
    /// Runs an Ansible playbook locally against the context directory. All
    /// paths are relative to the context dir.
    AnsibleLocal {
        /// The playbook file
        playbook: String,

        /// Vars files, each passed as `-e @<file>` to ansible-playbook
        #[serde(default)]
        vars_files: Option<Vec<String>>,

        /// Extra variables, passed to ansible-playbook as JSON via `-e`
        #[serde(default)]
        extra_vars: Option<HashMap<String, String>>,
    },
}

impl PreStep {
    pub fn run(&self, context_dir: &Path, build: &BuildSession) -> Result<()> {
        match self {
            Self::AnsibleLocal {
                playbook,
                vars_files,
                extra_vars,
            } => ansible::run_playbook(
                context_dir,
                playbook,
                None,
                vars_files,
                extra_vars,
                ansible::Connection::Local,
                build,
            ),
        }
    }
}

/// A `PostStep` runs against the booted VM over SSH after the install
/// completes. All paths are relative to the context directory.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub enum PostStep {
    /// Runs an Ansible playbook on the VM over SSH. The playbook should
    /// target `hosts: all`.
    Ansible {
        /// The playbook file
        playbook: String,

        /// Inventory file passed as `-i`; defaults to the VM's forwarded
        /// SSH port on 127.0.0.1
        #[serde(default)]
        inventory: Option<String>,

        /// Vars files, each passed as `-e @<file>` to ansible-playbook
        #[serde(default)]
        vars_files: Option<Vec<String>>,

        /// Extra variables, passed to ansible-playbook as JSON via `-e`
        #[serde(default)]
        extra_vars: Option<HashMap<String, String>>,
    },
    /// Uploads an executable from the host and runs it on the VM.
    HostExecutable {
        /// The path to the executable
        path: String,
    },
    /// Runs an inline shell command on the VM.
    Shell {
        /// The command to run
        command: String,
    },
}

impl PostStep {
    pub fn run(&self, ssh: &mut SshConnection, context_dir: &Path) -> Result<()> {
        match self {
            Self::Ansible {
                playbook,
                inventory,
                vars_files,
                extra_vars,
            } => ansible::run_playbook(
                context_dir,
                playbook,
                inventory.as_deref(),
                vars_files,
                extra_vars,
                ansible::Connection::Ssh(ssh),
                &ssh.build,
            ),
            Self::HostExecutable { path } => {
                info!(%path, "Running executable post-step");
                ssh.upload_run(&std::fs::read(context_dir.join(path))?, vec![])
                    .with_context(|| format!("Executable {path} failed"))
            }
            Self::Shell { command } => {
                info!("Running shell post-step");
                ssh.run(command)
            }
        }
    }
}

impl Prompt for Vec<PreStep> {}

impl Prompt for Vec<PostStep> {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_example_config_steps() -> Result<()> {
        let ron = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../examples/nixos/goldboot.ron"
        ))?;
        let config = crate::builder::os::os_config_from_ron(&ron)?;

        assert!(matches!(
            config.0.pre_steps(),
            [PreStep::AnsibleLocal {
                playbook,
                vars_files: None,
                extra_vars: Some(_),
            }] if playbook == "render-config.yml"
        ));
        assert!(matches!(config.0.post_steps(), [PostStep::Shell { .. }]));
        Ok(())
    }
}
