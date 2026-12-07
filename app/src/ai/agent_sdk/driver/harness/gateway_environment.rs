use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write as _;

use anyhow::{Context as _, Result, ensure};
use tempfile::NamedTempFile;
use warp_util::path::ShellFamily;

/// A private, single-use launcher that scopes gateway variables to the harness process tree.
pub(super) struct GatewayEnvironment {
    file: NamedTempFile,
    launch_command: String,
}

impl GatewayEnvironment {
    pub(super) fn new(
        env: &HashMap<OsString, OsString>,
        launch_command: &str,
        shell_family: ShellFamily,
    ) -> Result<Self> {
        let mut file = tempfile::Builder::new()
            .prefix("oz-harness-gateway-")
            .suffix(match shell_family {
                ShellFamily::Posix => ".sh",
                ShellFamily::PowerShell => ".json",
            })
            .tempfile()
            .context("Failed to create private harness gateway launcher")?;
        // Credential assignments must never reach shell tracing output.
        let mut script = match shell_family {
            ShellFamily::Posix => "set +x\nset +v\nset -e\n".to_owned(),
            ShellFamily::PowerShell => String::new(),
        };
        let mut json = serde_json::Map::new();
        for (name, value) in env {
            let name = name.to_str().context("Invalid gateway environment name")?;
            ensure!(
                !name.is_empty()
                    && name.bytes().enumerate().all(|(index, c)| {
                        c == b'_' || c.is_ascii_alphabetic() || (index > 0 && c.is_ascii_digit())
                    }),
                "Invalid gateway environment name"
            );
            let value = value
                .to_str()
                .context("Invalid gateway environment value")?;
            ensure!(!value.contains('\0'), "Invalid gateway environment value");
            match shell_family {
                ShellFamily::Posix => {
                    let value = value.replace('\'', "'\\''");
                    script.push_str(&format!("export {name}='{value}'\n"));
                }
                ShellFamily::PowerShell => {
                    json.insert(name.to_owned(), serde_json::Value::String(value.to_owned()));
                }
            }
        }
        match shell_family {
            ShellFamily::Posix => {
                script.push_str("rm -- \"$0\"\nexec ");
                script.push_str(launch_command);
                script.push('\n');
            }
            ShellFamily::PowerShell => {
                script = serde_json::to_string(&json)
                    .context("Failed to serialize harness gateway environment")?;
            }
        }
        file.write_all(script.as_bytes())
            .context("Failed to write harness gateway launcher")?;
        file.flush()
            .context("Failed to flush harness gateway launcher")?;
        Ok(Self {
            file,
            launch_command: launch_command.to_owned(),
        })
    }

    pub(super) fn command(&self, shell_family: ShellFamily) -> String {
        let path = self.file.path().display().to_string();
        let path = shell_family.shell_escape(&path);
        match shell_family {
            ShellFamily::Posix => format!("sh {path}"),
            ShellFamily::PowerShell => {
                let path = self.file.path().display().to_string().replace('\'', "''");
                let bridge = &self.launch_command;
                let script = format!(
                    "Set-PSDebug -Off; $ErrorActionPreference = 'Stop'; \
                     $config = Get-Content -Raw -Encoding UTF8 -LiteralPath '{path}' | ConvertFrom-Json; \
                     foreach ($property in $config.PSObject.Properties) {{ \
                     [Environment]::SetEnvironmentVariable($property.Name, [string]$property.Value, 'Process') \
                     }}; Remove-Item -LiteralPath '{path}' -Force; {bridge}; exit $LASTEXITCODE"
                ).replace('\'', "''");
                format!(
                    "& (Get-Process -Id $PID).Path -NoProfile -NonInteractive -Command '{script}' | Out-Host"
                )
            }
        }
    }
}

#[cfg(test)]
#[path = "gateway_environment_tests.rs"]
mod tests;
