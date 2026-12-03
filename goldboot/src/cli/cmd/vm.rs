use crate::registry::{
    Client,
    protocol::{BuildStatus, InputRequest, VmStep},
};
use anyhow::{Context, Result, bail};
use std::{path::PathBuf, process::ExitCode};

use super::VmCommands;

pub fn run(cmd: super::Commands, registry: &super::RegistryArgs) -> ExitCode {
    let super::Commands::Vm { build, command } = cmd else {
        panic!()
    };

    match execute(build, command, registry) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn execute(
    build: Option<String>,
    command: VmCommands,
    registry: &super::RegistryArgs,
) -> Result<ExitCode> {
    let client = registry.client().context("bad registry address")?;

    if let VmCommands::List = command {
        println!(
            "{:14} {:32} {:10} {:8} Created",
            "Build", "Image", "State", "Command"
        );
        for status in client.list_builds()? {
            println!(
                "{:14} {:32} {:10} {:<8} {}",
                status.id,
                format!("{}:{}", status.name, status.tag),
                format!("{:?}", status.state).to_lowercase(),
                status.command,
                chrono::DateTime::from_timestamp(status.created as i64, 0)
                    .unwrap_or_default()
                    .to_rfc2822(),
            );
        }
        return Ok(ExitCode::SUCCESS);
    }

    let id = resolve_build(&client, build)?;

    match command {
        VmCommands::List => unreachable!(),
        VmCommands::Status => {
            let status = client.build_status(&id)?;
            print_status(&status);
        }
        VmCommands::Logs { offset } => {
            for line in client.build_logs(&id, offset)?.lines {
                println!("{line}");
            }
        }
        VmCommands::Screenshot { output, rect } => {
            let rect = rect.as_deref().map(parse_rect).transpose()?;
            let screenshot = client.screenshot(&id, rect)?;
            let output = output
                .unwrap_or_else(|| PathBuf::from(format!("screenshots/{}.png", screenshot.hash)));
            if let Some(parent) = output.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(&output, &screenshot.png)
                .with_context(|| format!("write {}", output.display()))?;
            println!(
                "{} ({} x {}) hash {}",
                output.display(),
                screenshot.width,
                screenshot.height,
                screenshot.hash
            );
        }
        VmCommands::Text => println!("{}", client.screen_text(&id)?),
        VmCommands::Serial { offset, tail } => {
            let text = client.serial(&id, offset)?.text;
            match tail {
                Some(n) => {
                    let lines: Vec<&str> = text.lines().collect();
                    for line in &lines[lines.len().saturating_sub(n)..] {
                        println!("{line}");
                    }
                }
                None => print!("{text}"),
            }
        }
        VmCommands::Enter { text } => send(&client, &id, VmStep::Enter(text), None)?,
        VmCommands::Input { text } => send(&client, &id, VmStep::Input(text), None)?,
        VmCommands::Tab { text } => send(&client, &id, VmStep::Tab(text), None)?,
        VmCommands::Key { chord } => send(&client, &id, VmStep::Key(chord), None)?,
        VmCommands::Wait { seconds } => send(&client, &id, VmStep::Wait(seconds), Some(seconds))?,
        VmCommands::WaitOcr { pattern, timeout } => {
            send(&client, &id, VmStep::WaitTextOcr(pattern), Some(timeout))?
        }
        VmCommands::WaitSerial { pattern, timeout } => {
            send(&client, &id, VmStep::WaitTextSerial(pattern), Some(timeout))?
        }
        VmCommands::WaitScreen {
            hash,
            rect,
            timeout,
        } => {
            let step = match rect.as_deref().map(parse_rect).transpose()? {
                Some((top, left, width, height)) => VmStep::WaitScreenRect {
                    hash,
                    top,
                    left,
                    width,
                    height,
                },
                None => VmStep::WaitScreen(hash),
            };
            send(&client, &id, step, Some(timeout))?
        }
        VmCommands::Checkpoint { name } => {
            client.checkpoint(&id, &name)?;
            println!("Saved checkpoint '{name}'");
        }
        VmCommands::Restore { name } => {
            client.restore(&id, &name)?;
            println!("Restored checkpoint '{name}'");
        }
        VmCommands::History => {
            let mut held_at = None;
            for entry in client.history(&id)? {
                if held_at != Some(entry.command) {
                    println!("// Sent while held at command {}", entry.command);
                    held_at = Some(entry.command);
                }
                println!("{},", entry.step.to_macro());
            }
        }
        VmCommands::Continue { retry, detach } => {
            // Only show log lines produced after resuming
            let offset = client.build_logs(&id, usize::MAX)?.next;
            client.continue_build(&id, retry)?;
            if !detach {
                return Ok(super::build::follow(&client, &id, offset));
            }
        }
        VmCommands::Abort => {
            client.abort_build(&id)?;
            println!("Aborted build {id}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn send(client: &Client, id: &str, step: VmStep, timeout: Option<u64>) -> Result<()> {
    client.input(
        id,
        &InputRequest {
            steps: vec![step],
            timeout,
        },
    )
}

/// Pick the build a command applies to: the given one, else the only active
/// build, else the most recent build.
fn resolve_build(client: &Client, build: Option<String>) -> Result<String> {
    if let Some(id) = build {
        return Ok(id);
    }

    let builds = client.list_builds()?;
    let active: Vec<&BuildStatus> = builds.iter().filter(|b| b.state.is_active()).collect();
    match active.as_slice() {
        [only] => Ok(only.id.clone()),
        [] => builds
            .iter()
            .max_by_key(|b| b.created)
            .map(|b| b.id.clone())
            .context("the registry has no builds"),
        many => bail!(
            "several builds are active; pass --build with one of: {}",
            many.iter()
                .map(|b| b.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn print_status(status: &BuildStatus) {
    println!("Build:    {}", status.id);
    println!("Image:    {}:{}", status.name, status.tag);
    println!("State:    {}", format!("{:?}", status.state).to_lowercase());
    println!("Command:  {}", status.command);
    if let Some(hold) = &status.hold {
        println!("Held:     {}", hold.reason);
    }
    if let Some(error) = &status.error {
        println!("Error:    {error}");
    }
    if let Some(vm) = &status.vm {
        println!("VNC:      127.0.0.1:{}", vm.vnc_port);
        println!(
            "SSH:      port {} with key {}",
            vm.ssh_port, vm.ssh_private_key
        );
    }
}

/// Parse `top,left,width,height`.
fn parse_rect(rect: &str) -> Result<(u16, u16, u16, u16)> {
    let parts: Vec<u16> = rect
        .split(',')
        .map(|p| p.trim().parse::<u16>())
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("invalid rectangle '{rect}'"))?;
    match parts.as_slice() {
        [top, left, width, height] => Ok((*top, *left, *width, *height)),
        _ => bail!("invalid rectangle '{rect}': expected top,left,width,height"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rectangles() {
        assert_eq!(parse_rect("100,0,1024,200").unwrap(), (100, 0, 1024, 200));
        assert_eq!(parse_rect("1, 2, 3, 4").unwrap(), (1, 2, 3, 4));
        assert!(parse_rect("1,2,3").is_err());
        assert!(parse_rect("a,b,c,d").is_err());
    }
}
