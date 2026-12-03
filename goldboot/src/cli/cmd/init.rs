use anyhow::Result;
use console::Style;
use dialoguer::{Confirm, Input, Password, Select, theme::ColorfulTheme};
use goldboot_image::{ImageArch, validate_ref_segment};
use std::path::PathBuf;
use std::process::ExitCode;
use strum::IntoEnumIterator;
use tracing::{error, info};

use crate::{
    config::ConfigPath,
    registry::{
        Client,
        protocol::{OsConfigRequest, OsConfigResponse, OsEntry, PromptAnswer, PromptQuestion},
    },
};

fn print_banner() {
    if console::colors_enabled() {
        let style = Style::new().yellow();

        println!();
        for line in fossable::goldboot_word() {
            println!("  {}", style.apply_to(line));
        }
        println!();
    }
}

pub fn theme() -> ColorfulTheme {
    ColorfulTheme {
        values_style: Style::new().yellow().dim(),
        ..ColorfulTheme::default()
    }
}

/// Ask the user one question on behalf of the registry.
fn ask(question: &PromptQuestion, theme: &ColorfulTheme) -> Result<PromptAnswer> {
    Ok(match question {
        PromptQuestion::Input {
            prompt,
            default,
            allow_empty,
        } => {
            let mut input = Input::<String>::with_theme(theme)
                .with_prompt(prompt)
                .allow_empty(*allow_empty);
            if let Some(default) = default {
                input = input.default(default.clone());
            }
            PromptAnswer::Text(input.interact_text()?)
        }
        PromptQuestion::Password { prompt, confirm } => {
            let mut password = Password::with_theme(theme).with_prompt(prompt);
            if *confirm {
                password = password.with_confirmation("Confirm password", "Passwords do not match");
            }
            PromptAnswer::Text(password.interact()?)
        }
        PromptQuestion::Confirm { prompt, default } => PromptAnswer::Bool(
            Confirm::with_theme(theme)
                .with_prompt(prompt)
                .default(*default)
                .interact()?,
        ),
        PromptQuestion::Select {
            prompt,
            items,
            default,
        } => PromptAnswer::Index(
            Select::with_theme(theme)
                .with_prompt(prompt)
                .items(items)
                .default(*default)
                .interact()?,
        ),
    })
}

/// Walk the user through the registry's prompts for an OS and return the
/// resulting configuration. The registry replays every answer so far on each
/// request, so nothing is kept server-side between questions.
fn configure(client: &Client, os: &str, theme: &ColorfulTheme) -> Result<String> {
    let mut answers = Vec::new();
    loop {
        let request = OsConfigRequest {
            prompt: true,
            answers: answers.clone(),
        };
        match client.os_config(os, &request) {
            Ok(OsConfigResponse::Config { ron }) => return Ok(ron),
            Ok(OsConfigResponse::Question { question, notice }) => {
                if let Some(notice) = notice {
                    eprintln!("{notice}");
                }
                answers.push(ask(&question, theme)?);
            }
            Err(e) => {
                // The registry rejected the last answer; ask it again
                if answers.pop().is_none() {
                    return Err(e);
                }
                eprintln!("{e}");
            }
        }
    }
}

fn default_config(client: &Client, os: &str) -> Result<String> {
    match client.os_config(os, &OsConfigRequest::default())? {
        OsConfigResponse::Config { ron } => Ok(ron),
        OsConfigResponse::Question { .. } => {
            anyhow::bail!("registry asked a question for a default configuration")
        }
    }
}

pub fn run(cmd: super::Commands, registry: &super::RegistryArgs) -> ExitCode {
    match cmd {
        super::Commands::Init {
            name,
            os,
            mimic_hardware: _,
        } => {
            let cwd = std::env::current_dir().unwrap();

            // The registry owns the OS definitions, so it supplies the list
            // of types, their defaults, and their prompts.
            let supported = match registry.client().and_then(|c| Ok((c.list_os()?, c))) {
                Ok(s) => s,
                Err(e) => {
                    error!("Failed to query the registry for supported operating systems: {e:#}");
                    return ExitCode::FAILURE;
                }
            };
            let (os_list, client): (Vec<OsEntry>, Client) = supported;

            let mut image_name = name.clone().unwrap_or_else(|| "image".to_string());
            let mut name_provided = name.is_some();
            let mut elements: Vec<String> = Vec::new();

            if let Some(os_names) = os {
                for os_name in os_names {
                    if !os_list.iter().any(|d| d.name == os_name) {
                        error!("The registry does not support an OS named '{os_name}'");
                        return ExitCode::FAILURE;
                    }
                    match default_config(&client, &os_name) {
                        Ok(ron) => elements.push(ron),
                        Err(e) => {
                            error!("Failed to get the default {os_name} configuration: {e:#}");
                            return ExitCode::FAILURE;
                        }
                    }
                }
            }

            if elements.is_empty() {
                print_banner();

                let theme = theme();

                println!("Get ready to create a new image configuration!");
                println!("(it can be further edited later)");
                println!();

                image_name = loop {
                    let candidate: String = Input::with_theme(&theme)
                        .with_prompt("Image name?")
                        .with_initial_text(&image_name)
                        .interact_text()
                        .unwrap();
                    if let Err(e) = validate_ref_segment(&candidate) {
                        eprintln!("invalid name: {e}");
                        continue;
                    }
                    break candidate;
                };
                name_provided = true;

                let arch = {
                    let architectures: Vec<ImageArch> = ImageArch::iter().collect();
                    let choice_index = Select::with_theme(&theme)
                        .with_prompt("Image architecture?")
                        .default(0)
                        .items(&architectures)
                        .interact()
                        .unwrap();

                    architectures[choice_index]
                };

                loop {
                    // Once the image has an element, anything joining it must
                    // support multiboot
                    let candidates: Vec<&OsEntry> = os_list
                        .iter()
                        .filter(|d| d.architectures.contains(&arch))
                        .filter(|d| elements.is_empty() || d.alloy)
                        .collect();
                    if candidates.is_empty() {
                        error!("The registry supports no operating systems for {arch}");
                        return ExitCode::FAILURE;
                    }

                    let os_names: Vec<&str> = candidates.iter().map(|d| d.name.as_str()).collect();

                    let choice_index = Select::with_theme(&theme)
                        .with_prompt("Operating system?")
                        .items(&os_names)
                        .interact()
                        .unwrap();

                    let descriptor = candidates[choice_index];

                    let config = if Confirm::with_theme(&theme)
                        .with_prompt("Edit OS configuration?")
                        .interact()
                        .unwrap()
                    {
                        configure(&client, &descriptor.name, &theme)
                    } else {
                        default_config(&client, &descriptor.name)
                    };
                    match config {
                        Ok(ron) => elements.push(ron),
                        Err(e) => {
                            error!("Failed to configure {}: {e:#}", descriptor.name);
                            return ExitCode::FAILURE;
                        }
                    }

                    if !descriptor.alloy
                        || !Confirm::with_theme(&theme)
                            .with_prompt("Create an alloy image (multiboot)?")
                            .interact()
                            .unwrap()
                    {
                        break;
                    }
                }
            }

            // Pick filename based on whether a name was provided/chosen.
            let target_path: PathBuf = if name_provided {
                cwd.join(format!("{image_name}.goldboot.ron"))
            } else {
                cwd.join("goldboot.ron")
            };

            // Refuse to overwrite an existing config.
            if target_path.exists() {
                error!(
                    "Refusing to overwrite existing config at {}",
                    target_path.display()
                );
                return ExitCode::FAILURE;
            }

            let config_path = ConfigPath::with_path(target_path);
            match config_path.write(&elements) {
                Err(err) => {
                    error!(error = ?err, "Failed to write config file");
                    ExitCode::FAILURE
                }
                _ => {
                    info!(path = %config_path, "Wrote goldboot config successfully");
                    ExitCode::SUCCESS
                }
            }
        }
        _ => panic!(),
    }
}
