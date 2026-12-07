use crate::builder::{
    options::windows_users::WindowsUsers,
    prompt::{Prompt, Prompter},
};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use smart_default::SmartDefault;
use ssh_key::Algorithm;

/// An SSH server that starts with Windows: the OpenSSH Server that comes
/// with Windows, which Windows Update keeps up to date. Users log in with the
/// keys in their `authorized_keys`.
#[derive(Clone, Serialize, Deserialize, Debug, SmartDefault, PartialEq, Eq)]
#[serde(default)]
pub struct WindowsSshServer {
    /// Port to listen on
    #[default(22)]
    pub port: u16,

    /// Also allow logging in with a password
    pub password_authentication: bool,

    /// Shell that sessions start in
    pub default_shell: WindowsShell,
}

/// A shell for SSH sessions on Windows.
#[derive(Clone, Copy, Serialize, Deserialize, Debug, Default, PartialEq, Eq)]
pub enum WindowsShell {
    #[default]
    Cmd,
    PowerShell,
}

/// Where the keys of each user go on the installed system, in a file named
/// after them. A user's own profile doesn't exist until they first log on,
/// and Windows' default puts every administrator's keys in one file.
const AUTHORIZED_KEYS_DIR: &str = "authorized_keys";

/// Windows' own firewall rule for the SSH server, which only opens port 22.
const WINDOWS_FIREWALL_RULE: &str = "OpenSSH-Server-In-TCP";

const FIREWALL_RULE: &str = "goldboot-sshd";

impl Prompt for WindowsSshServer {
    fn prompt(&mut self, _prompter: &mut dyn Prompter) -> Result<()> {
        Ok(())
    }
}

impl WindowsSshServer {
    /// Check the server against the users who would log in to it.
    pub fn check(&self, users: &WindowsUsers) -> Result<()> {
        if self.port == 0 {
            bail!("The SSH server needs a port other than 0");
        }
        if !self.password_authentication && users.0.iter().all(|u| u.authorized_keys.is_empty()) {
            bail!(
                "Nobody could log in to the SSH server: give a user `authorized_keys` or set `password_authentication: true`"
            );
        }
        Ok(())
    }

    /// The server's `sshd_config`.
    pub fn sshd_config(&self) -> String {
        let yes_no = |b: bool| if b { "yes" } else { "no" };
        format!(
            "# Written by goldboot\n\
             Port {port}\n\
             PubkeyAuthentication yes\n\
             PasswordAuthentication {password}\n\
             AuthorizedKeysFile __PROGRAMDATA__/ssh/{AUTHORIZED_KEYS_DIR}/%u\n\
             Subsystem sftp sftp-server.exe\n",
            port = self.port,
            password = yes_no(self.password_authentication),
        )
    }

    /// A PowerShell script that configures the installed server for the
    /// given users and has it start with Windows.
    pub fn setup_script(&self, users: &WindowsUsers) -> String {
        let mut script = String::from(
            "$ErrorActionPreference = 'Stop'\r\n\
             function Check($what) { if ($LASTEXITCODE) { throw \"$what exited with $LASTEXITCODE\" } }\r\n\
             $ssh = Join-Path $env:ProgramData 'ssh'\r\n\
             New-Item -ItemType Directory -Force -Path $ssh | Out-Null\r\n",
        );
        // What Microsoft's install-sshd.ps1 gives it: Administrators own it,
        // and only they and SYSTEM may change it
        script.push_str(&set_acl(
            "$ssh",
            "O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;AU)",
        ));
        script.push_str(&format!(
            "[IO.File]::WriteAllText((Join-Path $ssh 'sshd_config'), {})\r\n",
            ps_quote(&self.sshd_config())
        ));

        // sshd only reads keys that nobody but administrators and SYSTEM can
        // change
        script.push_str(&format!(
            "$keys = Join-Path $ssh '{AUTHORIZED_KEYS_DIR}'\r\n\
             New-Item -ItemType Directory -Force -Path $keys | Out-Null\r\n"
        ));
        script.push_str(&set_acl(
            "$keys",
            "O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
        ));
        for user in users.0.iter().filter(|u| !u.authorized_keys.is_empty()) {
            let mut keys = user.authorized_keys.join("\n");
            keys.push('\n');
            script.push_str(&format!(
                "[IO.File]::WriteAllText((Join-Path $keys {}), {})\r\n",
                ps_quote(&user.username),
                ps_quote(&keys)
            ));
        }
        script.push_str("icacls $keys /setowner Administrators /T /Q | Out-Null; Check icacls\r\n");

        if self.default_shell == WindowsShell::PowerShell {
            script.push_str(
                "New-Item -Path 'HKLM:\\SOFTWARE\\OpenSSH' -Force | Out-Null\r\n\
                 New-ItemProperty -Path 'HKLM:\\SOFTWARE\\OpenSSH' -Name DefaultShell -PropertyType String -Force \
                 -Value (Join-Path $env:SystemRoot 'System32\\WindowsPowerShell\\v1.0\\powershell.exe') | Out-Null\r\n",
            );
        }

        script.push_str(&format!(
            "Get-NetFirewallRule -Name '{WINDOWS_FIREWALL_RULE}' -ErrorAction SilentlyContinue | Remove-NetFirewallRule\r\n\
             Get-NetFirewallRule -Name '{FIREWALL_RULE}' -ErrorAction SilentlyContinue | Remove-NetFirewallRule\r\n\
             New-NetFirewallRule -Name '{FIREWALL_RULE}' -DisplayName 'OpenSSH Server (sshd)' -Direction Inbound \
             -Protocol TCP -LocalPort {port} -Action Allow -Profile Any | Out-Null\r\n\
             Set-Service -Name sshd -StartupType Automatic\r\n",
            port = self.port
        ));
        script
    }
}

fn set_acl(path: &str, sddl: &str) -> String {
    format!(
        "$acl = Get-Acl -Path {path}\r\n\
         $acl.SetSecurityDescriptorSddlForm('{sddl}')\r\n\
         Set-Acl -Path {path} -AclObject $acl\r\n"
    )
}

/// Quote a string for PowerShell.
fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Why a line can't go in `authorized_keys`, if it can't: it must be a public
/// key as `ssh-keygen` writes it (`<type> <base64> [comment]`), of a type
/// sshd takes.
pub fn authorized_key_error(key: &str) -> Option<String> {
    let short: String = key.chars().take(40).collect();
    if key.contains(['\n', '\r']) {
        return Some(format!("Key '{short}…' must be on one line"));
    }
    match ssh_key::PublicKey::from_openssh(key.trim()).map(|k| k.algorithm()) {
        Err(error) => Some(format!(
            "Key '{short}…' isn't a public key (<type> <base64> [comment]): {error}"
        )),
        // sshd no longer takes DSA keys
        Ok(algorithm @ (Algorithm::Dsa | Algorithm::Other(_))) => Some(format!(
            "Key '{short}…' has an unsupported type '{algorithm}'"
        )),
        Ok(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::options::windows_users::WindowsUser;

    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGbdHnB4dkn5ruS3TMDMrcY9ctFDJtl7+a3TzgTxQsvR me@laptop";

    fn users(keys: Vec<&str>) -> WindowsUsers {
        WindowsUsers(vec![
            WindowsUser {
                username: "o'brien".into(),
                password: "pass".into(),
                administrator: true,
                authorized_keys: keys.into_iter().map(String::from).collect(),
            },
            WindowsUser {
                username: "guest".into(),
                password: "pass".into(),
                ..Default::default()
            },
        ])
    }

    #[test]
    fn sshd_config() {
        let config = WindowsSshServer::default().sshd_config();
        for line in [
            "Port 22",
            "PasswordAuthentication no",
            "AuthorizedKeysFile __PROGRAMDATA__/ssh/authorized_keys/%u",
        ] {
            assert!(config.contains(line), "missing {line} in {config}");
        }
        // Every administrator would share one file of keys
        assert!(!config.contains("Match"));

        let config = WindowsSshServer {
            port: 2200,
            password_authentication: true,
            ..Default::default()
        }
        .sshd_config();
        assert!(config.contains("Port 2200\n"));
        assert!(config.contains("PasswordAuthentication yes\n"));
    }

    #[test]
    fn setup_script() {
        let server = WindowsSshServer::default();
        let script = server.setup_script(&users(vec![KEY, KEY]));
        // A file of keys for each user that has some, named after them
        assert!(script.contains(&format!(
            "[IO.File]::WriteAllText((Join-Path $keys 'o''brien'), '{KEY}\n{KEY}\n')"
        )));
        assert!(!script.contains("'guest'"));
        assert!(script.contains("O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)')"));
        assert!(script.contains("-LocalPort 22 "));
        assert!(script.contains("Set-Service -Name sshd -StartupType Automatic"));
        assert!(!script.contains("DefaultShell"));

        let script = WindowsSshServer {
            default_shell: WindowsShell::PowerShell,
            ..Default::default()
        }
        .setup_script(&users(vec![KEY]));
        assert!(script.contains("-Name DefaultShell"));
    }

    #[test]
    fn somebody_can_log_in() {
        let server = WindowsSshServer::default();
        server.check(&users(vec![KEY])).unwrap();
        assert!(server.check(&users(vec![])).is_err());
        WindowsSshServer {
            password_authentication: true,
            ..Default::default()
        }
        .check(&users(vec![]))
        .unwrap();
        assert!(
            WindowsSshServer {
                port: 0,
                ..Default::default()
            }
            .check(&users(vec![KEY]))
            .is_err()
        );
    }

    #[test]
    fn authorized_keys() {
        assert_eq!(authorized_key_error(KEY), None);
        assert_eq!(
            authorized_key_error(KEY.trim_end_matches(" me@laptop")),
            None
        );
        for bad in [
            "",
            "ssh-ed25519",
            "ssh-dss AAAAB3NzaC1kc3MAAACBAP1/U4EddRIpUt9KnC7s5Of2EbdSPO9EAMMeP4C2USZpRV1AIlH7WT2NWPq",
            "ssh-ed25519 not*base64*at*all*here",
            // Base64, but not an Ed25519 key
            "ssh-ed25519 AAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            // The type doesn't match the key data
            "ssh-rsa AAAAC3NzaC1lZDI1NTE5AAAAIGbdHnB4dkn5ruS3TMDMrcY9ctFDJtl7+a3TzgTxQsvR",
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGbdHnB4dkn5\nruS3TMDMrcY9ctFDJtl7",
            "from=\"10.0.0.1\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGbdHnB4dkn5ruS3",
        ] {
            assert!(authorized_key_error(bad).is_some(), "{bad} accepted");
        }
        // A well-formed DSA key, which sshd no longer takes
        let dsa = authorized_key_error("ssh-dss AAAAB3NzaC1kc3MAAAABBQAAAAEFAAAAAQUAAAABBQ==");
        assert!(dsa.unwrap().contains("unsupported type 'ssh-dss'"));
    }
}
