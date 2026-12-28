//! Shared `ansible-playbook` invocation for the ansible pre/post steps.

use std::collections::HashMap;
use std::io::Read;
use std::os::{fd::AsRawFd, unix::process::CommandExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::info;

use crate::builder::{
    qemu::{LineLog, die_with_parent},
    session::BuildSession,
    ssh::SshConnection,
};

/// How long a command that's told to stop gets to do so.
const STOP_WAIT: Duration = Duration::from_secs(5);

/// How ansible reaches its target: `Local` runs the playbook on the host
/// itself; `Ssh` runs it against the VM's forwarded SSH port.
pub enum Connection<'a> {
    Local,
    Ssh(&'a SshConnection),
}

/// Run `ansible-playbook` from `cwd` (the context directory), so
/// playbook and vars-file paths in the config resolve relative to the
/// context dir. The playbook is stopped when `build` is aborted.
pub fn run_playbook(
    cwd: &Path,
    playbook: &str,
    inventory: Option<&str>,
    vars_files: &Option<Vec<String>>,
    extra_vars: &Option<HashMap<String, String>>,
    connection: Connection<'_>,
    build: &BuildSession,
) -> Result<()> {
    info!(%playbook, "Running ansible playbook");

    run_logged(
        playbook_command(cwd, playbook, inventory, vars_files, extra_vars, connection)?,
        build,
    )
}

/// Run a command on the registry host with its output in the build's log,
/// failing if it exits with a nonzero code or the build is aborted.
fn run_logged(mut cmd: Command, build: &BuildSession) -> Result<()> {
    let program = cmd.get_program().to_string_lossy().into_owned();

    // In a process group of its own, it isn't told when Ctrl-C ends the
    // registry
    die_with_parent(&mut cmd, libc::SIGTERM);

    // One pipe for both, so errors stay in order with the rest
    let (mut output, writer) = std::io::pipe()?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer)
        // Of its own, to stop what it runs along with it
        .process_group(0)
        .spawn()
        .with_context(|| format!("failed to launch {program}"))?;
    // It holds the writing ends, and the output only ends once they're closed
    drop(cmd);

    let mut log = LineLog::default();
    let mut buf = [0u8; 4096];
    loop {
        if let Err(aborted) = build.check_aborted() {
            log.flush();
            stop(&mut child)?;
            return Err(aborted);
        }
        if !readable(&output, Duration::from_millis(250))? {
            continue;
        }
        match output.read(&mut buf)? {
            0 => break,
            n => log.push(&buf[..n]),
        }
    }
    log.flush();

    let status = child.wait()?;
    if !status.success() {
        bail!("{program} exited with {status}");
    }
    Ok(())
}

/// Wait up to `timeout` for a pipe to have output, or to end.
fn readable(pipe: &impl AsRawFd, timeout: Duration) -> Result<bool> {
    let mut poll = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `poll` is one valid pollfd
    match unsafe { libc::poll(&mut poll, 1, timeout.as_millis() as libc::c_int) } {
        -1 => match std::io::Error::last_os_error() {
            e if e.kind() == std::io::ErrorKind::Interrupted => Ok(false),
            e => Err(e.into()),
        },
        ready => Ok(ready > 0),
    }
}

/// Stop a command that leads a process group. It's asked to at first, because
/// Ansible runs its tasks in sessions of their own, which only it can stop.
fn stop(child: &mut Child) -> Result<()> {
    let group = child.id() as libc::pid_t;
    let signal = |signal| {
        // SAFETY: the child hasn't been reaped, so the group is still its own
        unsafe { libc::killpg(group, signal) };
    };
    signal(libc::SIGTERM);
    let deadline = Instant::now() + STOP_WAIT;
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            signal(libc::SIGKILL);
            child.wait()?;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

fn playbook_command(
    cwd: &Path,
    playbook: &str,
    inventory: Option<&str>,
    vars_files: &Option<Vec<String>>,
    extra_vars: &Option<HashMap<String, String>>,
    connection: Connection<'_>,
) -> Result<Command> {
    let mut cmd = Command::new("ansible-playbook");
    cmd.current_dir(cwd);

    match connection {
        Connection::Local => {
            cmd.arg("-i").arg("localhost,").arg("-c").arg("local");
        }
        Connection::Ssh(ssh) => {
            // Single-host inventory pointing at the VM's forwarded SSH port;
            // playbooks should target `hosts: all`.
            cmd.arg("-i")
                .arg(inventory.unwrap_or("127.0.0.1,"))
                // One argument, or ansible-playbook takes the value for an
                // option of its own
                .arg("--ssh-common-args=-oStrictHostKeyChecking=no");

            let mut vars = serde_json::Map::new();
            vars.insert("ansible_port".into(), ssh.port.into());
            vars.insert("ansible_user".into(), ssh.username.clone().into());
            vars.insert(
                "ansible_ssh_private_key_file".into(),
                // Relative to the registry's directory when its --data-dir
                // is, and ansible runs in another one
                std::path::absolute(&ssh.private_key)?
                    .display()
                    .to_string()
                    .into(),
            );
            vars.insert("ansible_connection".into(), "ssh".into());
            cmd.arg("-e")
                .arg(serde_json::Value::Object(vars).to_string());
        }
    }

    if let Some(files) = vars_files {
        for f in files {
            cmd.arg("-e").arg(format!("@{f}"));
        }
    }
    if let Some(vars) = extra_vars {
        // JSON form so values containing spaces or quotes survive intact
        cmd.arg("-e").arg(serde_json::to_string(vars)?);
    }
    cmd.arg(playbook);
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::qemu::OsCategory;
    use std::ffi::OsStr;

    fn args(cmd: &Command) -> Vec<&OsStr> {
        cmd.get_args().collect()
    }

    #[test]
    fn local_command_args() -> Result<()> {
        let extra_vars = Some(HashMap::from([(
            "hostname".to_string(),
            "with space".to_string(),
        )]));
        let cmd = playbook_command(
            Path::new("/tmp"),
            "render.yml",
            None,
            &Some(vec!["vars.yml".to_string()]),
            &extra_vars,
            Connection::Local,
        )?;

        assert_eq!(
            args(&cmd),
            vec![
                "-i",
                "localhost,",
                "-c",
                "local",
                "-e",
                "@vars.yml",
                "-e",
                r#"{"hostname":"with space"}"#,
                "render.yml",
            ]
        );
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/tmp")));
        Ok(())
    }

    #[test]
    fn ssh_command_args() -> Result<()> {
        let ssh = SshConnection {
            username: "root".to_string(),
            private_key: "data/id".into(),
            port: 10022,
            session: ssh2::Session::new()?,
            os: OsCategory::Linux,
            build: BuildSession::new(false),
        };
        let cmd = playbook_command(
            Path::new("/tmp"),
            "post.yml",
            None,
            &None,
            &None,
            Connection::Ssh(&ssh),
        )?;

        let vars = serde_json::json!({
            "ansible_connection": "ssh",
            "ansible_port": 10022,
            "ansible_ssh_private_key_file": std::env::current_dir()?.join("data/id"),
            "ansible_user": "root",
        })
        .to_string();
        assert_eq!(
            args(&cmd),
            vec![
                "-i",
                "127.0.0.1,",
                "--ssh-common-args=-oStrictHostKeyChecking=no",
                "-e",
                &vars,
                "post.yml",
            ]
        );
        Ok(())
    }

    /// Whoever started the build only sees its log, so that has to say why a
    /// playbook failed.
    #[test]
    fn output_is_logged() {
        use crate::builds::{BuildLogLayer, capture_log};
        use tracing_subscriber::layer::SubscriberExt;

        let session = BuildSession::new(false);
        let subscriber = tracing_subscriber::registry().with(BuildLogLayer);
        let error = tracing::subscriber::with_default(subscriber, || {
            let _capture = capture_log(session.clone());
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg("echo task; echo reason >&2; exit 2");
            run_logged(cmd, &session).unwrap_err()
        });

        assert_eq!(error.to_string(), "sh exited with exit status: 2");
        assert_eq!(
            session.logs(0).0,
            ["DEBUG (step) task", "DEBUG (step) reason"]
        );
    }

    /// Aborting a build ends a command that would run for a minute, along
    /// with what it started.
    #[test]
    fn aborting_stops_a_command() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pid_file = dir.path().join("pid");
        let session = BuildSession::new(false);

        let aborter = std::thread::spawn({
            let (session, pid_file) = (session.clone(), pid_file.clone());
            move || {
                let deadline = Instant::now() + Duration::from_secs(20);
                while !pid_file.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                session.abort();
            }
        });
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg("sleep 60 & echo $! > tmp && mv tmp pid; wait")
            .current_dir(dir.path());
        let start = Instant::now();
        let error = run_logged(cmd, &session).unwrap_err();
        aborter.join().unwrap();

        assert_eq!(error.to_string(), "build aborted");
        assert!(start.elapsed() < Duration::from_secs(30));

        // What's left of it is reaped by init, if at all
        let pid = std::fs::read_to_string(&pid_file)?;
        let stat = Path::new("/proc").join(pid.trim()).join("stat");
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::fs::read_to_string(&stat).is_ok_and(|stat| !stat.contains(") Z ")) {
            assert!(Instant::now() < deadline, "sleep is still running");
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }
}
