use anyhow::{Context, Result, bail};
use console::Style;
use dialoguer::{Confirm, Input, Password, Select, theme::ColorfulTheme};
use goldboot_image::{ImageArch, validate_ref_segment};
use std::process::ExitCode;
use strum::IntoEnumIterator;

use crate::{
    config::ConfigPath,
    registry::{
        Client,
        protocol::{OsConfigRequest, OsConfigResponse, OsEntry, PromptAnswer, PromptQuestion},
    },
};

fn print_banner() {
    if let Some(emblem) = cilki::terminal::banner(&cilki::emblem::GOLDBOOT, 56, 7) {
        println!();
        print!("{emblem}");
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
fn configure(
    client: &Client,
    os: &str,
    name: &str,
    arch: ImageArch,
    theme: &ColorfulTheme,
) -> Result<String> {
    let mut answers = Vec::new();
    loop {
        let request = OsConfigRequest {
            name: name.to_string(),
            arch: Some(arch),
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

fn default_config(
    client: &Client,
    os: &str,
    name: &str,
    arch: Option<ImageArch>,
) -> Result<String> {
    let request = OsConfigRequest {
        name: name.to_string(),
        arch,
        ..Default::default()
    };
    match client.os_config(os, &request)? {
        OsConfigResponse::Config { ron } => Ok(ron),
        OsConfigResponse::Question { .. } => {
            anyhow::bail!("registry asked a question for a default configuration")
        }
    }
}

pub fn run(
    name: Option<String>,
    os: Option<Vec<String>>,
    registry: &super::RegistryArgs,
) -> Result<ExitCode> {
    // Refuse to overwrite an existing config.
    let config_path = ConfigPath::in_dir(std::env::current_dir()?);
    if config_path.path().exists() {
        bail!("Refusing to overwrite existing config at {config_path}");
    }
    if let Some(name) = &name {
        validate_ref_segment(name)
            .map_err(|e| anyhow::anyhow!("Invalid image name '{name}': {e}"))?;
    }

    // The registry owns the OS definitions, so it supplies the list of types,
    // their defaults, and their prompts.
    let (os_list, client): (Vec<OsEntry>, Client) = registry
        .client()
        .and_then(|c| Ok((c.list_os()?, c)))
        .context("Failed to query the registry for supported operating systems")?;

    // Every element takes the name of the image, so more than one makes it a
    // multiboot image
    let mut image_name = name.unwrap_or_else(|| "image".to_string());
    let mut elements: Vec<String> = Vec::new();

    let os = os.unwrap_or_default();
    for os_name in &os {
        let Some(descriptor) = os_list.iter().find(|d| d.name == *os_name) else {
            bail!("The registry does not support an OS named '{os_name}'");
        };
        if os.len() > 1 && !descriptor.alloy {
            bail!("{os_name} can't be part of a multiboot image; give it a config of its own");
        }
        elements.push(
            default_config(&client, os_name, &image_name, None)
                .with_context(|| format!("Failed to get the default {os_name} configuration"))?,
        );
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
                .interact_text()?;
            if let Err(e) = validate_ref_segment(&candidate) {
                eprintln!("invalid name: {e}");
                continue;
            }
            break candidate;
        };

        let arch = {
            let architectures: Vec<ImageArch> = ImageArch::iter()
                .filter(|arch| os_list.iter().any(|os| os.architectures.contains(arch)))
                .collect();
            let choice_index = Select::with_theme(&theme)
                .with_prompt("Image architecture?")
                .default(0)
                .items(&architectures)
                .interact()?;

            architectures[choice_index]
        };

        loop {
            // Once the image has an element, anything joining it must support
            // multiboot
            let candidates: Vec<&OsEntry> = os_list
                .iter()
                .filter(|d| d.architectures.contains(&arch))
                .filter(|d| elements.is_empty() || d.alloy)
                .collect();
            if candidates.is_empty() {
                bail!("The registry supports no operating systems for {arch}");
            }

            let os_names: Vec<&str> = candidates.iter().map(|d| d.name.as_str()).collect();

            let choice_index = Select::with_theme(&theme)
                .with_prompt("Operating system?")
                .items(&os_names)
                .interact()?;

            let descriptor = candidates[choice_index];

            let config = if Confirm::with_theme(&theme)
                .with_prompt("Edit OS configuration?")
                .interact()?
            {
                configure(&client, &descriptor.name, &image_name, arch, &theme)
            } else {
                default_config(&client, &descriptor.name, &image_name, Some(arch))
            };
            elements
                .push(config.with_context(|| format!("Failed to configure {}", descriptor.name))?);

            if !descriptor.alloy
                || !Confirm::with_theme(&theme)
                    .with_prompt("Create an alloy image (multiboot)?")
                    .interact()?
            {
                break;
            }
        }
    }

    config_path
        .write(&elements)
        .context("Failed to write config file")?;
    println!("Wrote {config_path}");
    Ok(ExitCode::SUCCESS)
}
