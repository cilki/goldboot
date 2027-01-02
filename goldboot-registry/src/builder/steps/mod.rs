//! Build steps that run around the image build. A `PreStep` runs on the
//! registry host before the VM boots and may freely modify the build's
//! context directory (the registry's own copy of the uploaded directory).
//! A `PostStep` runs against the booted VM over SSH after the install
//! completes. The files they're given are [`ContextPath`]s: in the build
//! context, at paths relative to the directory of the config.

use std::collections::HashMap;

use crate::builder::options::context_path::ContextPath;
use crate::builder::prompt::Prompt;
use crate::builder::{Builder, qemu::GuestConnection, ssh::SshConnection};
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
    /// paths are relative to the directory of the config.
    AnsibleLocal {
        /// The playbook file
        playbook: ContextPath,

        /// Vars files, each passed as `-e @<file>` to ansible-playbook
        #[serde(default)]
        vars_files: Option<Vec<ContextPath>>,

        /// Extra variables, passed to ansible-playbook as JSON via `-e`
        #[serde(default)]
        extra_vars: Option<HashMap<String, String>>,
    },
}

impl PreStep {
    pub fn run(&self, worker: &Builder) -> Result<()> {
        match self {
            Self::AnsibleLocal {
                playbook,
                vars_files,
                extra_vars,
            } => {
                check_playbook(worker, playbook, vars_files)?;
                ansible::run_playbook(
                    &worker.context_dir,
                    playbook,
                    None,
                    vars_files,
                    extra_vars,
                    ansible::Connection::Local,
                    &worker.session,
                )
            }
        }
    }
}

/// Check that the files a playbook is run with are in the build context.
/// Ansible is still given their paths as the config has them, which is where
/// it looks for what a playbook refers to.
fn check_playbook(
    worker: &Builder,
    playbook: &ContextPath,
    vars_files: &Option<Vec<ContextPath>>,
) -> Result<()> {
    for path in std::iter::once(playbook).chain(vars_files.iter().flatten()) {
        worker.context_path(path)?;
    }
    Ok(())
}

/// A `PostStep` runs against the booted VM over SSH after the install
/// completes. All paths are relative to the directory of the config.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub enum PostStep {
    /// Runs an Ansible playbook on the VM over SSH. The playbook should
    /// target `hosts: all`.
    Ansible {
        /// The playbook file
        playbook: ContextPath,

        /// Inventory file passed as `-i`; defaults to the VM's forwarded
        /// SSH port on 127.0.0.1
        #[serde(default)]
        inventory: Option<String>,

        /// Vars files, each passed as `-e @<file>` to ansible-playbook
        #[serde(default)]
        vars_files: Option<Vec<ContextPath>>,

        /// Extra variables, passed to ansible-playbook as JSON via `-e`
        #[serde(default)]
        extra_vars: Option<HashMap<String, String>>,
    },
    /// Uploads an executable from the host and runs it on the VM.
    HostExecutable {
        /// The path to the executable
        path: ContextPath,
    },
    /// Runs an inline shell command on the VM.
    Shell {
        /// The command to run
        command: String,
    },
}

impl PostStep {
    pub fn run(&self, ssh: &mut SshConnection, worker: &Builder) -> Result<()> {
        match self {
            Self::Ansible {
                playbook,
                inventory,
                vars_files,
                extra_vars,
            } => {
                check_playbook(worker, playbook, vars_files)?;
                ansible::run_playbook(
                    &worker.context_dir,
                    playbook,
                    inventory.as_deref(),
                    vars_files,
                    extra_vars,
                    ansible::Connection::Ssh(ssh),
                    &ssh.build,
                )
            }
            Self::HostExecutable { path } => {
                info!(%path, "Running executable post-step");
                ssh.upload_run(&std::fs::read(worker.context_path(path)?)?, vec![])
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
    use std::path::Path;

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
            }] if playbook.as_path() == Path::new("render-config.yml")
        ));
        assert!(matches!(config.0.post_steps(), [PostStep::Shell { .. }]));
        Ok(())
    }

    /// The files of a step come from the build context, not from wherever
    /// on the registry's machine a path leads.
    #[test]
    fn step_files_are_context_paths() {
        let parse = |steps: &str| {
            crate::builder::os::os_config_from_ron(&format!(r#"NixOs(name: "nix", {steps})"#))
        };
        parse(
            r#"pre_steps: [AnsibleLocal(playbook: "../render.yml", vars_files: ["vars.yml"])],
               post_steps: [
                   Ansible(playbook: "site.yml", inventory: "10.0.0.1,"),
                   HostExecutable(path: "scripts/setup.sh"),
               ]"#,
        )
        .unwrap();

        for steps in [
            r#"pre_steps: [AnsibleLocal(playbook: "/etc/ansible/site.yml")]"#,
            r#"pre_steps: [AnsibleLocal(playbook: "site.yml", vars_files: ["/etc/vars.yml"])]"#,
            r#"post_steps: [Ansible(playbook: "/etc/ansible/site.yml")]"#,
            r#"post_steps: [HostExecutable(path: "/etc/shadow")]"#,
            r#"post_steps: [HostExecutable(path: "")]"#,
        ] {
            let error = parse(steps).unwrap_err().to_string();
            assert!(error.contains("build context"), "{steps}: {error}");
        }
    }
}
