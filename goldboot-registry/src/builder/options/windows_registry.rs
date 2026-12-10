use crate::builder::prompt::Prompt;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Values to set in the Windows registry.
///
/// Nobody has logged on to an image when it's built, so `HKCU` values go to
/// the default user's profile, which every account starts from at its first
/// logon.
#[derive(Clone, Serialize, Deserialize, Debug, Default, PartialEq, Eq)]
pub struct WindowsRegistry(pub Vec<RegistryValue>);

/// A value to set in the Windows registry.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub struct RegistryValue {
    /// Key that holds the value, which is created if it doesn't exist (e.g.
    /// `HKLM\SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate\AU`). It
    /// starts with `HKLM`, `HKCU`, or `HKCR`, or the long name of one
    /// (`HKEY_LOCAL_MACHINE`).
    pub key: String,

    /// Name of the value. Leave it out to set the key's default value.
    #[serde(default)]
    pub name: String,

    pub value: RegistryData,
}

/// The type and data of a registry value.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub enum RegistryData {
    /// `REG_SZ`
    String(String),
    /// `REG_EXPAND_SZ`: a string with environment variables that are
    /// expanded when it's read (e.g. `%SystemRoot%\System32`)
    ExpandString(String),
    /// `REG_DWORD`
    Dword(u32),
    /// `REG_QWORD`
    Qword(u64),
    /// `REG_MULTI_SZ`
    MultiString(Vec<String>),
    /// `REG_BINARY`
    Binary(Vec<u8>),
}

/// The name the default user's hive is loaded under in `HKEY_USERS` while
/// its values are set.
const DEFAULT_USER_MOUNT: &str = "goldboot-default";

/// Windows' limits on the names of keys and values.
const MAX_KEY_NAME: usize = 255;
const MAX_VALUE_NAME: usize = 16383;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Hive {
    LocalMachine,
    DefaultUser,
}

impl Prompt for WindowsRegistry {}

impl RegistryValue {
    /// The hive that holds the value's key, and the key's path in it.
    fn location(&self) -> Result<(Hive, String)> {
        let key = &self.key;
        let (root, path) = key.split_once('\\').unwrap_or((key, ""));
        // PowerShell writes the roots as drives
        let root = root.strip_suffix(':').unwrap_or(root);
        let (hive, prefix) = match root.to_ascii_uppercase().as_str() {
            "HKLM" | "HKEY_LOCAL_MACHINE" => (Hive::LocalMachine, ""),
            // A view of this key merged with the one of whoever reads it
            "HKCR" | "HKEY_CLASSES_ROOT" => (Hive::LocalMachine, "SOFTWARE\\Classes\\"),
            "HKCU" | "HKEY_CURRENT_USER" => (Hive::DefaultUser, ""),
            "HKU" | "HKEY_USERS" => bail!(
                "Registry key '{key}' is in HKEY_USERS, but no user has a profile when the image is built; use HKCU for a value that every user starts with"
            ),
            _ => bail!("Registry key '{key}' must start with HKLM\\, HKCU\\, or HKCR\\"),
        };

        if path.is_empty() {
            bail!("Registry key '{key}' names a hive, not a key in it");
        }
        if key.chars().any(char::is_control) {
            bail!(
                "Registry key '{}' has a control character",
                key.escape_debug()
            );
        }
        for name in path.split('\\') {
            if name.is_empty() {
                bail!("Registry key '{key}' has an empty name in its path");
            }
            if name.encode_utf16().count() > MAX_KEY_NAME {
                bail!("Registry key '{key}' has a name longer than {MAX_KEY_NAME} characters");
            }
        }
        Ok((hive, format!("{prefix}{path}")))
    }

    /// The value as error messages refer to it.
    fn describe(&self) -> String {
        if self.name.is_empty() {
            format!("the default value of '{}'", self.key)
        } else {
            format!("'{}' in '{}'", self.name, self.key)
        }
    }

    /// Check what the build can before Windows is installed.
    fn check(&self) -> Result<()> {
        if self.name.chars().any(char::is_control) {
            bail!(
                "Registry value '{}' in '{}' has a control character in its name",
                self.name.escape_debug(),
                self.key
            );
        }
        if self.name.encode_utf16().count() > MAX_VALUE_NAME {
            bail!(
                "A registry value in '{}' has a name longer than {MAX_VALUE_NAME} characters",
                self.key
            );
        }

        // A string ends at its first null character
        let strings: &[String] = match &self.value {
            RegistryData::String(s) | RegistryData::ExpandString(s) => std::slice::from_ref(s),
            RegistryData::MultiString(strings) => strings,
            _ => &[],
        };
        if strings.iter().any(|s| s.contains('\0')) {
            bail!("Registry value {} has a null character", self.describe());
        }
        // And a list of them at its first empty string
        if matches!(self.value, RegistryData::MultiString(_))
            && strings.iter().any(String::is_empty)
        {
            bail!(
                "Registry value {} has an empty string, which a MultiString can't hold",
                self.describe()
            );
        }
        Ok(())
    }
}

impl RegistryData {
    /// The name of the type in .NET's `RegistryValueKind`.
    fn kind(&self) -> &'static str {
        match self {
            RegistryData::String(_) => "String",
            RegistryData::ExpandString(_) => "ExpandString",
            RegistryData::Dword(_) => "DWord",
            RegistryData::Qword(_) => "QWord",
            RegistryData::MultiString(_) => "MultiString",
            RegistryData::Binary(_) => "Binary",
        }
    }

    /// The data as a PowerShell expression of the type .NET expects.
    fn expression(&self) -> String {
        match self {
            RegistryData::String(s) | RegistryData::ExpandString(s) => ps_quote(s),
            // .NET takes the numbers as signed, and rejects ones that don't
            // fit rather than storing the same bits
            RegistryData::Dword(n) => format!("[int]{}", *n as i32),
            RegistryData::Qword(n) => format!("[long]{}", *n as i64),
            RegistryData::MultiString(strings) => {
                let strings: Vec<String> = strings.iter().map(|s| ps_quote(s)).collect();
                format!("[string[]]@({})", strings.join(", "))
            }
            RegistryData::Binary(bytes) => {
                let bytes: Vec<String> = bytes.iter().map(u8::to_string).collect();
                format!("[byte[]]@({})", bytes.join(", "))
            }
        }
    }
}

impl WindowsRegistry {
    /// Check the values before anything is installed.
    pub fn check(&self) -> Result<()> {
        let mut seen = HashSet::new();
        for value in &self.0 {
            let (hive, path) = value.location()?;
            value.check()?;
            // The names of keys and values are case-insensitive
            if !seen.insert((hive, path.to_lowercase(), value.name.to_lowercase())) {
                bail!("Registry value {} is set twice", value.describe());
            }
        }
        Ok(())
    }

    /// A PowerShell script that sets the values. It must run as an
    /// administrator or as SYSTEM, and it fails at the first value it can't
    /// set.
    pub fn setup_script(&self) -> Result<String> {
        self.check()?;

        let mut machine = String::new();
        let mut default_user = String::new();
        for value in &self.0 {
            let (base, path, lines) = match value.location()? {
                (Hive::LocalMachine, path) => ("$machine", path, &mut machine),
                (Hive::DefaultUser, path) => (
                    "$users",
                    format!("{DEFAULT_USER_MOUNT}\\{path}"),
                    &mut default_user,
                ),
            };
            // Unlike PowerShell's registry provider, which reads * and [ in
            // a key's path as wildcards, .NET takes the path as it is. The
            // data stays an expression in the call, where PowerShell can't
            // wrap it in something .NET doesn't know.
            lines.push_str(&format!(
                "$key = {base}.CreateSubKey({path}); \
                 $key.SetValue({name}, {data}, [Microsoft.Win32.RegistryValueKind]::{kind}); \
                 $key.Close()\r\n",
                path = ps_quote(&path),
                name = ps_quote(&value.name),
                data = value.value.expression(),
                kind = value.value.kind(),
            ));
        }

        // Windows PowerShell reads a script as ANSI unless it starts with a
        // byte order mark
        let mut script = String::from("\u{feff}$ErrorActionPreference = 'Stop'\r\n");
        // A 32-bit process would otherwise be redirected to WOW6432Node
        script.push_str("$view = [Microsoft.Win32.RegistryView]::Registry64\r\n");
        if !machine.is_empty() {
            script.push_str(
                "$machine = [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, $view)\r\n",
            );
            script.push_str(&machine);
        }
        if !default_user.is_empty() {
            let mount = format!("HKU\\{DEFAULT_USER_MOUNT}");
            // The hive can't be unloaded while a key in it is open. Only
            // the last command's exit code is checked after the block, so
            // a failure to unload doesn't hide the error that came first.
            script.push_str(&format!(
                "reg load '{mount}' \"$env:SystemDrive\\Users\\Default\\NTUSER.DAT\" | Out-Null\r\n\
                 if ($LASTEXITCODE) {{ throw \"reg load exited with $LASTEXITCODE\" }}\r\n\
                 try {{\r\n\
                 $users = [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::Users, $view)\r\n\
                 {default_user}\
                 }} finally {{\r\n\
                 if ($key) {{ $key.Close() }}\r\n\
                 [GC]::Collect(); [GC]::WaitForPendingFinalizers()\r\n\
                 reg unload '{mount}' | Out-Null\r\n\
                 }}\r\n\
                 if ($LASTEXITCODE) {{ throw \"reg unload exited with $LASTEXITCODE\" }}\r\n"
            ));
        }
        Ok(script)
    }
}

/// Quote a string for PowerShell, which also takes the typographic single
/// quotes as the end of a string.
fn ps_quote(value: &str) -> String {
    let mut quoted = String::from("'");
    for c in value.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted.push('\'');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(key: &str, name: &str, value: RegistryData) -> RegistryValue {
        RegistryValue {
            key: key.to_string(),
            name: name.to_string(),
            value,
        }
    }

    fn script(values: Vec<RegistryValue>) -> String {
        WindowsRegistry(values).setup_script().unwrap()
    }

    #[test]
    fn deserialize() -> Result<()> {
        let registry: WindowsRegistry = ron::from_str(
            r#"WindowsRegistry([
                RegistryValue(key: r"HKLM\SOFTWARE\Example", name: "Enabled", value: Dword(0x10)),
                RegistryValue(key: r"HKLM\SOFTWARE\Example", value: String("default")),
                RegistryValue(key: r"HKCU\Software\Example", name: "Path", value: ExpandString(r"%APPDATA%\Example")),
                RegistryValue(key: r"HKLM\SOFTWARE\Example", name: "Big", value: Qword(18446744073709551615)),
                RegistryValue(key: r"HKLM\SOFTWARE\Example", name: "List", value: MultiString(["a", "b"])),
                RegistryValue(key: r"HKLM\SOFTWARE\Example", name: "Raw", value: Binary([0, 255])),
            ])"#,
        )?;
        registry.check()?;
        assert_eq!(registry.0[0].value, RegistryData::Dword(16));
        assert_eq!(registry.0[1].name, "");
        assert_eq!(registry.0[5].value, RegistryData::Binary(vec![0, 255]));

        // A DWORD is 32 bits, and unsigned
        for bad in ["Dword(4294967296)", "Dword(-1)"] {
            let config = format!(r#"RegistryValue(key: "HKLM\\A", name: "n", value: {bad})"#);
            assert!(
                ron::from_str::<RegistryValue>(&config).is_err(),
                "{bad} accepted"
            );
        }
        Ok(())
    }

    #[test]
    fn machine_values() {
        let script = script(vec![
            value(
                r"HKLM\SOFTWARE\Policies\Example",
                "Enabled",
                RegistryData::Dword(1),
            ),
            value(
                r"hkey_local_machine\SOFTWARE\Example",
                "",
                RegistryData::String("it's".into()),
            ),
            value(
                r"HKLM:\SOFTWARE\Example",
                "All",
                RegistryData::Dword(u32::MAX),
            ),
            value(
                r"HKLM\SOFTWARE\Example",
                "Big",
                RegistryData::Qword(u64::MAX),
            ),
            value(
                r"HKLM\SOFTWARE\Example",
                "Path",
                RegistryData::ExpandString(r"%SystemRoot%\System32".into()),
            ),
            value(
                r"HKLM\SOFTWARE\Example",
                "List",
                RegistryData::MultiString(vec!["a".into(), "b c".into()]),
            ),
            value(
                r"HKLM\SOFTWARE\Example",
                "None",
                RegistryData::MultiString(vec![]),
            ),
            value(
                r"HKLM\SOFTWARE\Example",
                "Raw",
                RegistryData::Binary(vec![0, 255]),
            ),
        ]);

        assert!(script.starts_with("\u{feff}$ErrorActionPreference = 'Stop'\r\n"));
        for line in [
            "$key = $machine.CreateSubKey('SOFTWARE\\Policies\\Example'); $key.SetValue('Enabled', [int]1, [Microsoft.Win32.RegistryValueKind]::DWord); $key.Close()\r\n",
            "$key = $machine.CreateSubKey('SOFTWARE\\Example'); $key.SetValue('', 'it''s', [Microsoft.Win32.RegistryValueKind]::String); $key.Close()\r\n",
            // The same bits, as the signed numbers .NET takes
            "$key.SetValue('All', [int]-1, [Microsoft.Win32.RegistryValueKind]::DWord)",
            "$key.SetValue('Big', [long]-1, [Microsoft.Win32.RegistryValueKind]::QWord)",
            "$key.SetValue('Path', '%SystemRoot%\\System32', [Microsoft.Win32.RegistryValueKind]::ExpandString)",
            "$key.SetValue('List', [string[]]@('a', 'b c'), [Microsoft.Win32.RegistryValueKind]::MultiString)",
            "$key.SetValue('None', [string[]]@(), [Microsoft.Win32.RegistryValueKind]::MultiString)",
            "$key.SetValue('Raw', [byte[]]@(0, 255), [Microsoft.Win32.RegistryValueKind]::Binary)",
        ] {
            assert!(script.contains(line), "missing {line} in {script}");
        }
        // No user's hive is needed
        assert!(!script.contains("reg load"));
        assert!(!script.contains("$users"));
    }

    #[test]
    fn classes_are_the_machines() {
        let script = script(vec![value(
            r"HKCR\*\shell\Example",
            "",
            RegistryData::String("Example".into()),
        )]);
        assert!(script.contains(r"$machine.CreateSubKey('SOFTWARE\Classes\*\shell\Example')"));
    }

    #[test]
    fn user_values_go_to_the_default_profile() {
        let script = script(vec![
            value(
                r"HKCU\Software\Example",
                "Theme",
                RegistryData::String("dark".into()),
            ),
            value(
                r"HKEY_CURRENT_USER\Software\Example",
                "Size",
                RegistryData::Dword(2),
            ),
        ]);

        let load = script
            .find(r#"reg load 'HKU\goldboot-default' "$env:SystemDrive\Users\Default\NTUSER.DAT""#)
            .unwrap();
        let first = script
            .find(r"$key = $users.CreateSubKey('goldboot-default\Software\Example'); $key.SetValue('Theme', 'dark', ")
            .unwrap();
        let second = script.find("$key.SetValue('Size', [int]2, ").unwrap();
        let unload = script.find(r"reg unload 'HKU\goldboot-default'").unwrap();
        assert!(
            load < first && first < second && second < unload,
            "{script}"
        );
        assert!(!script.contains("$machine"));
    }

    #[test]
    fn quoting() {
        assert_eq!(ps_quote("plain"), "'plain'");
        assert_eq!(ps_quote("it's"), "'it''s'");
        // PowerShell ends a string at these too
        assert_eq!(ps_quote("it\u{2019}s"), "'it\u{2019}\u{2019}s'");
        assert_eq!(
            ps_quote("\u{2018}a\u{201b}"),
            "'\u{2018}\u{2018}a\u{201b}\u{201b}'"
        );
        // Nothing else is special in a single-quoted string
        assert_eq!(ps_quote("$env:x `n \"q\" %y%"), "'$env:x `n \"q\" %y%'");
    }

    #[test]
    fn invalid_keys() {
        for key in [
            "",
            "HKLM",
            "HKLM\\",
            "HKLM:",
            r"HKLM\SOFTWARE\\Example",
            r"HKLM\SOFTWARE\Example\",
            "HKLM/SOFTWARE/Example",
            r"SOFTWARE\Example",
            r"HKCC\Software\Example",
            // Nobody has a profile yet
            r"HKU\.DEFAULT\Software\Example",
            r"HKEY_USERS\S-1-5-18\Software\Example",
            "HKLM\\SOFTWARE\\Exam\nple",
            &format!(r"HKLM\SOFTWARE\{}", "a".repeat(256)),
        ] {
            let registry = WindowsRegistry(vec![value(key, "n", RegistryData::Dword(1))]);
            assert!(registry.check().is_err(), "{key} accepted");
            assert!(registry.setup_script().is_err(), "{key} accepted");
        }
        let longest = format!(r"HKLM\SOFTWARE\{}", "a".repeat(255));
        WindowsRegistry(vec![value(&longest, "n", RegistryData::Dword(1))])
            .check()
            .unwrap();
    }

    #[test]
    fn invalid_values() {
        for (name, data) in [
            ("a\0b", RegistryData::Dword(1)),
            ("line\nbreak", RegistryData::Dword(1)),
            ("n", RegistryData::String("a\0b".into())),
            ("n", RegistryData::ExpandString("\0".into())),
            (
                "n",
                RegistryData::MultiString(vec!["a".into(), "b\0".into()]),
            ),
            ("n", RegistryData::MultiString(vec!["a".into(), "".into()])),
        ] {
            let registry =
                WindowsRegistry(vec![value(r"HKLM\SOFTWARE\Example", name, data.clone())]);
            assert!(registry.check().is_err(), "{name:?} = {data:?} accepted");
        }

        // Names can have backslashes, and strings can be empty or have lines
        WindowsRegistry(vec![
            value(
                r"HKLM\SOFTWARE\Example",
                r"C:\Program Files\App.exe",
                RegistryData::Dword(1),
            ),
            value(
                r"HKLM\SOFTWARE\Example",
                "Empty",
                RegistryData::String("".into()),
            ),
            value(
                r"HKLM\SOFTWARE\Example",
                "Lines",
                RegistryData::String("a\r\nb".into()),
            ),
            value(
                r"HKLM\SOFTWARE\Example",
                "Nothing",
                RegistryData::Binary(vec![]),
            ),
        ])
        .check()
        .unwrap();
    }

    #[test]
    fn duplicate_values() {
        let set = |a: (&str, &str), b: (&str, &str)| {
            WindowsRegistry(vec![
                value(a.0, a.1, RegistryData::Dword(1)),
                value(b.0, b.1, RegistryData::Dword(2)),
            ])
            .check()
        };

        assert!(
            set(
                (r"HKLM\SOFTWARE\Example", "n"),
                (r"HKLM\SOFTWARE\Example", "n")
            )
            .is_err()
        );
        // In any spelling of the same place
        assert!(
            set(
                (r"HKLM\SOFTWARE\Example", "Name"),
                (r"hkey_local_machine\software\EXAMPLE", "name")
            )
            .is_err()
        );
        assert!(set((r"HKCR\.txt", ""), (r"HKLM\SOFTWARE\Classes\.txt", "")).is_err());

        set(
            (r"HKLM\SOFTWARE\Example", "a"),
            (r"HKLM\SOFTWARE\Example", "b"),
        )
        .unwrap();
        set(
            (r"HKLM\SOFTWARE\Example", "n"),
            (r"HKCU\SOFTWARE\Example", "n"),
        )
        .unwrap();
        set(
            (r"HKLM\SOFTWARE\Example", ""),
            (r"HKLM\SOFTWARE\Example\Sub", ""),
        )
        .unwrap();
    }
}
