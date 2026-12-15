use crate::error::{DeployError, Result};
use crate::nix::{ActivationMode, StorePath, SystemType};
use crate::process::r#async::run_command;
use crate::process::{CommandResult, OutputMode};
use crate::shell;
use crate::ssh_options::{
    destination_args, nix_sshopts, run_bounded, ssh_options, Keepalive, CONNECT_TIMEOUT_SECS,
    PROBE_TIMEOUT,
};
use async_trait::async_trait;
use std::time::Duration;

use super::{
    activation_mode_to_string, command_failed, helper_found, should_update_profile, stdout_of,
    store_path_from_resolved, DeployBackend, DeployTarget, HostSystems, CURRENT_SYSTEM_LINK,
    HELPER_CHECK, SYSTEM_PROFILE_LINK,
};

/// Convert command args to a shell-like string representation for error messages
fn args_to_command_string(program: &str, args: &[&str]) -> String {
    shell::join(std::iter::once(program).chain(args.iter().copied()))
}

const READ_HOST_SYSTEMS_ARGS: [&str; 4] =
    ["readlink", "-f", CURRENT_SYSTEM_LINK, SYSTEM_PROFILE_LINK];

/// Parse `readlink -f <current-system> <system-profile>`, which prints one line per link
fn host_systems_from_output(host: &str, result: &CommandResult) -> Result<HostSystems> {
    if !result.status.success() {
        return Err(command_failed(host, READ_HOST_SYSTEMS_ARGS.join(" "), result).into());
    }
    let stdout = String::from_utf8_lossy(&result.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    let [running, next_boot] = lines.as_slice() else {
        return Err(DeployError::Failed {
            host: host.to_string(),
            source: std::io::Error::other(format!(
                "Expected 2 lines from `{}`, got: {:?}",
                READ_HOST_SYSTEMS_ARGS.join(" "),
                stdout
            )),
        }
        .into());
    };
    Ok(HostSystems {
        running: store_path_from_resolved(host, CURRENT_SYSTEM_LINK, running)?,
        next_boot: store_path_from_resolved(host, SYSTEM_PROFILE_LINK, next_boot)?,
    })
}

/// SSH-based deployer using subprocess commands (MVP implementation)
pub struct SshDeployBackend {
    /// Optional SSH user (defaults to root in target)
    pub ssh_user: Option<String>,
    /// Output mode for subprocess operations
    pub output_mode: OutputMode,
    /// ssh, or in tests a fake: the program followed by its leading arguments
    ssh_command: Vec<String>,
    probe_timeout: Duration,
    /// ssh-add, or in tests a fake, like `ssh_command`
    ssh_add_command: Vec<String>,
    agent_timeout: Duration,
}

impl SshDeployBackend {
    pub fn new() -> Self {
        Self {
            ssh_user: None,
            output_mode: OutputMode::Display,
            ssh_command: vec!["ssh".to_string()],
            probe_timeout: PROBE_TIMEOUT,
            ssh_add_command: vec!["ssh-add".to_string()],
            agent_timeout: crate::ssh_options::AGENT_CHECK_TIMEOUT,
        }
    }

    /// Runs `script` with sh in place of ssh-add, as `with_fake_ssh` does for ssh
    #[cfg(test)]
    fn with_fake_ssh_add(mut self, script: &std::path::Path, timeout: Duration) -> Self {
        self.ssh_add_command = vec!["sh".to_string(), script.display().to_string()];
        self.agent_timeout = timeout;
        self
    }

    /// Checks the agent at `socket`, if there is one
    async fn check_agent(&self, socket: Option<std::ffi::OsString>) -> Result<()> {
        use crate::ssh_options::{ssh_agent_status, AgentStatus};
        if socket.is_none() {
            return Ok(());
        }
        let mut args: Vec<&str> = self.ssh_add_command[1..]
            .iter()
            .map(String::as_str)
            .collect();
        args.push("-l");
        match ssh_agent_status(&self.ssh_add_command[0], &args, self.agent_timeout).await? {
            AgentStatus::Responsive => {}
            AgentStatus::Unreachable { reason } => {
                tracing::warn!(
                    "the ssh-agent can't be reached, ssh will only try key files: {reason}"
                )
            }
            AgentStatus::Unchecked { reason } => {
                tracing::warn!("could not check the ssh-agent: {reason}")
            }
        }
        Ok(())
    }

    /// Runs `script` with sh in place of ssh. Running it through sh rather
    /// than executing it avoids ETXTBSY when another test forks while the
    /// script is still open for writing.
    #[cfg(test)]
    fn with_fake_ssh(mut self, script: &std::path::Path, probe_timeout: Duration) -> Self {
        self.ssh_command = vec!["sh".to_string(), script.display().to_string()];
        self.probe_timeout = probe_timeout;
        self
    }

    fn ssh_program(&self) -> &str {
        &self.ssh_command[0]
    }

    pub fn with_user(mut self, user: impl Into<String>) -> Self {
        self.ssh_user = Some(user.into());
        self
    }

    pub fn with_output_mode(mut self, mode: OutputMode) -> Self {
        self.output_mode = mode;
        self
    }

    pub fn with_quiet(self) -> Self {
        self.with_output_mode(OutputMode::Capture)
    }

    fn get_destination(&self, target: &DeployTarget) -> String {
        target.ssh_destination_as(self.ssh_user.as_deref())
    }

    /// Build SSH command args with proper flags
    fn ssh_args(
        &self,
        target: &DeployTarget,
        keepalive: Keepalive,
        remote_args: &[&str],
    ) -> Vec<String> {
        let mut args = self.ssh_command[1..].to_vec();
        args.extend(ssh_options(CONNECT_TIMEOUT_SECS, keepalive, target.port));
        args.extend(destination_args(self.get_destination(target)));
        // The host's login shell parses the command, and unit names hold
        // backslashes and globs
        args.extend(remote_args.iter().map(|arg| shell::quote(arg).into_owned()));
        args
    }

    async fn check_helper_available(&self, target: &DeployTarget) -> Result<bool> {
        let result = self.probe(target, &HELPER_CHECK).await?;
        helper_found(&self.get_destination(target), &result)
    }

    /// Runs `remote_args` on the host, within the probe timeout
    async fn probe(&self, target: &DeployTarget, remote_args: &[&str]) -> Result<CommandResult> {
        let args = self.ssh_args(target, Keepalive::Probe, remote_args);
        let args_refs: Vec<&str> = args.iter().map(String::as_str).collect();

        Ok(
            run_bounded(self.ssh_program(), &args_refs, self.probe_timeout)
                .await
                .map_err(|source| DeployError::SshFailed {
                    destination: self.get_destination(target),
                    source,
                })?,
        )
    }
}

#[async_trait]
impl DeployBackend for SshDeployBackend {
    async fn preflight(&self) -> Result<()> {
        self.check_agent(std::env::var_os("SSH_AUTH_SOCK")).await
    }

    async fn copy_closure(&self, target: &DeployTarget, store_path: &StorePath) -> Result<()> {
        let ssh_target = format!("ssh://{}", self.get_destination(target));

        let args = ["copy", "--to", &ssh_target, store_path.as_str()];
        let command = args_to_command_string("nix", &args);
        let sshopts = nix_sshopts(std::env::var("NIX_SSHOPTS").ok().as_deref(), target.port);
        let env = [("NIX_SSHOPTS", sshopts.as_str())];

        let result = run_command("nix", &args, self.output_mode, None, None, &env)
            .await
            .map_err(|e| DeployError::Failed {
                host: target.hostname.clone(),
                source: e,
            })?;

        if !result.status.success() {
            return Err(command_failed(&target.hostname, command, &result).into());
        }

        Ok(())
    }

    async fn host_systems(&self, target: &DeployTarget) -> Result<HostSystems> {
        let result = self.probe(target, &READ_HOST_SYSTEMS_ARGS).await?;
        host_systems_from_output(&target.hostname, &result)
    }

    async fn inspect(
        &self,
        target: &DeployTarget,
        program: &str,
        args: &[String],
    ) -> Result<String> {
        let remote_args: Vec<&str> = std::iter::once(program)
            .chain(args.iter().map(String::as_str))
            .collect();
        let result = self.probe(target, &remote_args).await?;
        stdout_of(&target.hostname, program, args, &result)
    }

    async fn activate(
        &self,
        target: &DeployTarget,
        store_path: &StorePath,
        mode: ActivationMode,
        system_type: SystemType,
    ) -> Result<()> {
        let mode_arg = activation_mode_to_string(mode);

        let helper_available = self.check_helper_available(target).await?;
        if !helper_available && system_type == SystemType::Darwin {
            return Err(DeployError::DarwinHelperMissing {
                host: target.hostname.clone(),
            }
            .into());
        }

        // Only update profile separately if helper is NOT available
        // When helper is available, it handles profile update internally
        if !helper_available && should_update_profile(mode) {
            // Run nix-env via SSH to update the system profile
            let nix_env_args = [
                "sudo",
                "nix-env",
                "--profile",
                "/nix/var/nix/profiles/system",
                "--set",
                store_path.as_str(),
            ];
            let ssh_args = self.ssh_args(target, Keepalive::Probe, &nix_env_args);
            let ssh_args_refs: Vec<&str> = ssh_args.iter().map(|s| s.as_str()).collect();

            let result = run_command(
                self.ssh_program(),
                &ssh_args_refs,
                self.output_mode,
                None,
                None,
                &[],
            )
            .await
            .map_err(|e| DeployError::Failed {
                host: target.hostname.clone(),
                source: std::io::Error::new(
                    e.kind(),
                    format!("Failed to update system profile: {}", e),
                ),
            })?;

            if !result.status.success() {
                let command_display = format!(
                    "sudo nix-env --profile /nix/var/nix/profiles/system --set {}",
                    store_path.as_str()
                );
                return Err(command_failed(&target.hostname, command_display, &result).into());
            }
        }

        let (remote_args, command) = if helper_available {
            let args = vec![
                "sudo".to_string(),
                "snowglobe-activate".to_string(),
                store_path.as_str().to_string(),
                mode_arg.to_string(),
            ];
            let cmd =
                args_to_command_string("ssh", &args.iter().map(|s| s.as_str()).collect::<Vec<_>>());
            (args, cmd)
        } else {
            tracing::warn!(
                "snowglobe-activate not found on {}, falling back to direct activation. \
                 For better security, add the snowglobe module to your NixOS configuration.",
                target.hostname
            );

            let switch_to_configuration =
                format!("{}/bin/switch-to-configuration", store_path.as_str());
            let args = vec![
                "sudo".to_string(),
                switch_to_configuration,
                mode_arg.to_string(),
            ];
            let cmd =
                args_to_command_string("ssh", &args.iter().map(|s| s.as_str()).collect::<Vec<_>>());
            (args, cmd)
        };

        let remote_args_refs: Vec<&str> = remote_args.iter().map(|s| s.as_str()).collect();
        let ssh_args = self.ssh_args(target, Keepalive::Never, &remote_args_refs);
        let ssh_args_refs: Vec<&str> = ssh_args.iter().map(|s| s.as_str()).collect();

        let result = run_command(
            self.ssh_program(),
            &ssh_args_refs,
            self.output_mode,
            None,
            None,
            &[],
        )
        .await
        .map_err(|e| DeployError::SshFailed {
            destination: self.get_destination(target),
            source: e,
        })?;

        if !result.status.success() {
            return Err(command_failed(&target.hostname, command, &result).into());
        }

        Ok(())
    }
}

impl Default for SshDeployBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_destination_default() {
        let deployer = SshDeployBackend::new();
        let target = DeployTarget {
            user: Some("root".to_string()),
            hostname: "hedgehog.example.com".to_string(),
            port: None,
        };

        assert_eq!(
            deployer.get_destination(&target),
            "root@hedgehog.example.com"
        );
    }

    #[test]
    fn test_get_destination_with_user() {
        let deployer = SshDeployBackend::new().with_user("deploy");
        let target = DeployTarget {
            user: Some("root".to_string()),
            hostname: "hedgehog.example.com".to_string(),
            port: None,
        };

        assert_eq!(
            deployer.get_destination(&target),
            "deploy@hedgehog.example.com"
        );
    }

    #[test]
    fn test_host_systems_from_output_success() {
        let result = command_result(
            0,
            "/nix/store/new-nixos-system-hedgehog\n/nix/store/staged-nixos-system-hedgehog\n",
            "",
        );

        let systems = host_systems_from_output("hedgehog", &result).unwrap();

        assert_eq!(
            systems.running.as_str(),
            "/nix/store/new-nixos-system-hedgehog"
        );
        assert_eq!(
            systems.next_boot.as_str(),
            "/nix/store/staged-nixos-system-hedgehog"
        );
    }

    #[test]
    fn test_host_systems_from_output_command_failure() {
        let result = command_result(255, "", "ssh: Could not resolve hostname hedgehog");

        let err = host_systems_from_output("hedgehog", &result).unwrap_err();

        match err {
            crate::error::SnowError::Deploy(DeployError::CommandFailed {
                exit_code,
                stderr,
                ..
            }) => {
                assert_eq!(exit_code, 255);
                assert!(stderr.contains("Could not resolve hostname"));
            }
            other => panic!("expected CommandFailed, got {:?}", other),
        }
    }

    #[test]
    fn test_host_systems_from_output_rejects_wrong_line_count() {
        let one_line = command_result(0, "/nix/store/new-nixos-system-hedgehog\n", "");
        let with_banner = command_result(
            0,
            "Welcome to hedgehog!\n/nix/store/a-system\n/nix/store/b-system\n",
            "",
        );

        assert!(host_systems_from_output("hedgehog", &one_line).is_err());
        assert!(host_systems_from_output("hedgehog", &with_banner).is_err());
    }

    #[test]
    fn test_host_systems_from_output_rejects_non_store_path() {
        let result = command_result(0, "/run/current-system\n/nix/store/b-system\n", "");

        assert!(host_systems_from_output("hedgehog", &result).is_err());
    }

    #[test]
    fn test_host_systems_from_output_names_the_bad_link() {
        let result = command_result(0, "/nix/store/a-system\n/nix/var/nix/profiles/system\n", "");

        let err = host_systems_from_output("hedgehog", &result).unwrap_err();

        assert!(format!("{:?}", err).contains("/nix/var/nix/profiles/system resolved to"));
    }

    #[tokio::test]
    async fn test_copy_closure_error_includes_stderr() {
        let deployer = SshDeployBackend::new();
        let target = DeployTarget {
            user: Some("root".to_string()),
            hostname: "nonexistent.invalid".to_string(),
            port: None,
        };
        let store_path = StorePath::new("/nix/store/fake-path".to_string());

        let result = deployer.copy_closure(&target, &store_path).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        let err_string = format!("{:?}", err);

        assert!(
            err_string.contains("DeployError") || err_string.contains("Failed"),
            "Error should be a deployment error: {}",
            err_string
        );
    }

    #[tokio::test]
    async fn test_copy_closure_quiet_mode_captures_stderr() {
        let deployer = SshDeployBackend::new().with_quiet();
        let target = DeployTarget {
            user: Some("root".to_string()),
            hostname: "nonexistent.invalid".to_string(),
            port: None,
        };
        let store_path = StorePath::new("/nix/store/fake-path".to_string());

        let result = deployer.copy_closure(&target, &store_path).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        let err_string = format!("{:?}", err);

        assert!(
            err_string.contains("DeployError") || err_string.contains("Failed"),
            "Error should be captured in quiet mode: {}",
            err_string
        );
    }

    #[tokio::test]
    async fn test_activate_error_includes_stderr() {
        let deployer = SshDeployBackend::new();
        let target = DeployTarget {
            user: Some("root".to_string()),
            hostname: "nonexistent.invalid".to_string(),
            port: None,
        };
        let store_path = StorePath::new("/nix/store/fake-path".to_string());

        let result = deployer
            .activate(
                &target,
                &store_path,
                ActivationMode::Test,
                SystemType::NixOS,
            )
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        let err_string = format!("{:?}", err);

        assert!(
            err_string.contains("DeployError")
                || err_string.contains("SshFailed")
                || err_string.contains("Failed"),
            "Error should indicate SSH/deployment failure: {}",
            err_string
        );
    }

    #[tokio::test]
    async fn test_host_systems_times_out_when_ssh_hangs() {
        let (_dir, deployer) = fake_ssh_deployer("exec sleep 30");

        let err = deployer.host_systems(&condor()).await.unwrap_err();

        assert!(crate::error::is_timeout(&err), "{err:?}");
    }

    #[test]
    fn test_ssh_args_bound_the_connection_but_only_probes_drop_silent_hosts() {
        let deployer = SshDeployBackend::new().with_user("pusher");
        let target = DeployTarget {
            user: None,
            hostname: "condor.example.com".to_string(),
            port: None,
        };

        let probe = deployer
            .ssh_args(&target, Keepalive::Probe, &READ_HOST_SYSTEMS_ARGS)
            .join(" ");
        let activation = deployer
            .ssh_args(&target, Keepalive::Never, &["sudo", "snowglobe-activate"])
            .join(" ");

        assert!(
            probe.contains("-o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -o ForwardAgent=no"),
            "{probe}"
        );
        assert!(probe.ends_with("-- pusher@condor.example.com readlink -f /run/current-system /nix/var/nix/profiles/system"), "{probe}");
        assert!(
            activation
                .contains("-o ConnectTimeout=10 -o ForwardAgent=no -- pusher@condor.example.com"),
            "{activation}"
        );
        assert!(!activation.contains("ServerAlive"), "{activation}");
    }

    #[test]
    fn test_ssh_args_has_batch_mode() {
        let deployer = SshDeployBackend::new();
        let target = DeployTarget {
            user: Some("root".to_string()),
            hostname: "example.com".to_string(),
            port: Some(2222),
        };

        let args = deployer.ssh_args(&target, Keepalive::Probe, &["echo", "test"]);

        assert!(
            args.contains(&"BatchMode=yes".to_string()),
            "SSH args should include BatchMode: {:?}",
            args
        );

        assert!(
            args.contains(&"2222".to_string()),
            "SSH args should include port: {:?}",
            args
        );
    }

    #[test]
    fn test_args_to_command_string_basic() {
        assert_eq!(
            args_to_command_string("ssh", &["user@host"]),
            "ssh 'user@host'"
        );
    }

    #[test]
    fn test_args_to_command_string_with_spaces() {
        assert_eq!(
            args_to_command_string("ssh", &["user@host", "some command with spaces"]),
            "ssh 'user@host' 'some command with spaces'"
        );
    }

    #[test]
    fn test_args_to_command_string_no_args() {
        assert_eq!(args_to_command_string("nix", &[]), "nix");
    }

    #[test]
    fn test_args_to_command_string_multiple_args() {
        assert_eq!(
            args_to_command_string("nix", &["copy", "--to", "ssh://host", "/nix/store/path"]),
            "nix copy --to 'ssh://host' /nix/store/path"
        );
    }

    #[test]
    fn test_args_to_command_string_with_quotes() {
        assert_eq!(
            args_to_command_string("echo", &[r#"value with "quotes""#]),
            r#"echo 'value with "quotes"'"#
        );
    }

    #[test]
    fn test_args_to_command_string_with_dollar_signs() {
        assert_eq!(
            args_to_command_string("sh", &["-c", "echo $HOME"]),
            "sh -c 'echo $HOME'"
        );
    }

    #[test]
    fn test_args_to_command_string_with_backslashes() {
        assert_eq!(
            args_to_command_string("echo", &[r#"path\with\backslashes"#]),
            r#"echo 'path\with\backslashes'"#
        );
    }

    #[test]
    fn test_args_to_command_string_with_pipes_and_redirects() {
        assert_eq!(
            args_to_command_string("sh", &["-c", "cat file | grep pattern > output"]),
            "sh -c 'cat file | grep pattern > output'"
        );
    }

    #[test]
    fn test_args_to_command_string_empty_arg() {
        assert_eq!(args_to_command_string("test", &[""]), "test ''");
    }

    fn fake_ssh_deployer(script: &str) -> (tempfile::TempDir, SshDeployBackend) {
        let dir = tempfile::tempdir().unwrap();
        let fake_ssh = dir.path().join("ssh");
        std::fs::write(&fake_ssh, script).unwrap();
        let deployer = SshDeployBackend::new().with_fake_ssh(&fake_ssh, Duration::from_secs(1));
        (dir, deployer)
    }

    fn condor() -> DeployTarget {
        DeployTarget {
            user: None,
            hostname: "condor.example.com".to_string(),
            port: None,
        }
    }

    #[tokio::test]
    async fn test_helper_is_available_when_command_finds_it() {
        let (_dir, deployer) = fake_ssh_deployer("exit 0");

        assert!(deployer.check_helper_available(&condor()).await.unwrap());
    }

    #[tokio::test]
    async fn test_helper_is_missing_when_command_does_not_find_it() {
        let (_dir, deployer) = fake_ssh_deployer("exit 1");

        assert!(!deployer.check_helper_available(&condor()).await.unwrap());
    }

    #[tokio::test]
    async fn test_helper_check_fails_when_ssh_cannot_connect() {
        let (_dir, deployer) = fake_ssh_deployer(
            "echo 'ssh: connect to host condor.example.com port 22: Connection refused' >&2; exit 255",
        );

        let err = deployer
            .check_helper_available(&condor())
            .await
            .unwrap_err();

        assert!(
            crate::error::error_chain(&err).contains("Connection refused"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn test_helper_check_fails_when_the_login_shell_cannot_run_it() {
        let (_dir, deployer) =
            fake_ssh_deployer("echo 'command: Command not found.' >&2; exit 127");

        let err = deployer
            .check_helper_available(&condor())
            .await
            .unwrap_err();

        let reason = crate::error::error_chain(&err);
        assert!(reason.contains("exit status: 127"), "{reason}");
        assert!(reason.contains("Command not found"), "{reason}");
    }

    #[tokio::test]
    async fn test_helper_check_times_out_when_ssh_hangs() {
        let (_dir, deployer) = fake_ssh_deployer("exec sleep 30");

        let err = deployer
            .check_helper_available(&condor())
            .await
            .unwrap_err();

        assert!(crate::error::is_timeout(&err), "{err:?}");
    }

    /// A fake ssh that logs each remote command and exits with
    /// `helper_status` for the helper check and 0 otherwise
    fn recording_deployer(helper_status: i32) -> (tempfile::TempDir, SshDeployBackend) {
        let (dir, deployer) = fake_ssh_deployer(&format!(
            r#"while [ "$1" != pusher@condor.example.com ]; do [ $# -gt 0 ] || exit 99; shift; done; shift
echo "$*" >> "$(dirname "$0")/commands"
case "$*" in "command -v"*) exit {helper_status} ;; esac"#
        ));
        (dir, deployer.with_user("pusher"))
    }

    fn logged_commands(dir: &tempfile::TempDir) -> Vec<String> {
        std::fs::read_to_string(dir.path().join("commands"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    const CONDOR_SYSTEM: &str = "/nix/store/6c3x8d0yq2l1-nixos-system-condor-26.05";

    #[tokio::test]
    async fn test_activate_runs_the_helper_when_installed() {
        let (dir, deployer) = recording_deployer(0);

        deployer
            .activate(
                &condor(),
                &StorePath::new(CONDOR_SYSTEM.to_string()),
                ActivationMode::Switch,
                SystemType::NixOS,
            )
            .await
            .unwrap();

        assert_eq!(
            logged_commands(&dir),
            [
                "command -v snowglobe-activate".to_string(),
                format!("sudo snowglobe-activate {CONDOR_SYSTEM} switch"),
            ]
        );
    }

    /// A fake ssh that logs each remote command and prints `show_output`
    /// for the failing units query
    fn failing_units_deployer(show_output: &str) -> (tempfile::TempDir, SshDeployBackend) {
        let (dir, deployer) = fake_ssh_deployer(&format!(
            r#"while [ "$1" != pusher@condor.example.com ]; do [ $# -gt 0 ] || exit 99; shift; done; shift
echo "$*" >> "$(dirname "$0")/commands"
case "$*" in "systemctl show"*) printf %s '{show_output}' ;; esac"#
        ));
        (dir, deployer.with_user("pusher"))
    }

    #[tokio::test]
    async fn test_failing_units_quotes_the_query_for_the_remote_shell() {
        let fsck = r"systemd-fsck@dev-disk-by\x2dlabel-data.service";
        let show =
            format!("Id={fsck}\nActiveState=activating\nSubState=auto-restart\nExecMainStatus=1\n");
        let (dir, deployer) = failing_units_deployer(&show);

        let failing = deployer.failing_units(&condor()).await.unwrap();

        assert_eq!(failing, [fsck]);
        assert_eq!(
            logged_commands(&dir),
            ["systemctl show --state=failed,auto-restart \
              --property=Id,ActiveState,SubState,ExecMainStatus '*'"]
        );
    }

    #[tokio::test]
    async fn test_inspect_fails_when_the_command_fails() {
        let (_dir, deployer) =
            fake_ssh_deployer("echo 'systemctl: command not found' >&2; exit 127");

        let err = deployer
            .inspect(&condor(), "systemctl", &["show".to_string()])
            .await
            .unwrap_err();

        assert!(err.to_string().contains("systemctl show"), "{err}");
    }

    #[tokio::test]
    async fn missing_helper_uses_the_profile_only_for_persistent_modes() {
        for (mode, argument, update_profile) in [
            (ActivationMode::Switch, "switch", true),
            (ActivationMode::Boot, "boot", true),
            (ActivationMode::Test, "test", false),
            (ActivationMode::DryActivate, "dry-activate", false),
        ] {
            let (dir, deployer) = recording_deployer(1);
            deployer
                .activate(
                    &condor(),
                    &StorePath::new(CONDOR_SYSTEM.to_owned()),
                    mode,
                    SystemType::NixOS,
                )
                .await
                .unwrap();
            let mut expected = vec!["command -v snowglobe-activate".to_owned()];
            if update_profile {
                expected.push(format!(
                    "sudo nix-env --profile /nix/var/nix/profiles/system --set {CONDOR_SYSTEM}"
                ));
            }
            expected.push(format!(
                "sudo {CONDOR_SYSTEM}/bin/switch-to-configuration {argument}"
            ));
            assert_eq!(logged_commands(&dir), expected, "{mode:?}");
        }
    }

    const FALCON_SYSTEM: &str = "/nix/store/9w2k5r7p1m3d-darwin-system-26.05.7a1c2e4";

    #[tokio::test]
    async fn test_activate_darwin_runs_the_helper_when_installed() {
        let (dir, deployer) = recording_deployer(0);

        deployer
            .activate(
                &condor(),
                &StorePath::new(FALCON_SYSTEM.to_string()),
                ActivationMode::Switch,
                SystemType::Darwin,
            )
            .await
            .unwrap();

        assert_eq!(
            logged_commands(&dir),
            [
                "command -v snowglobe-activate".to_string(),
                format!("sudo snowglobe-activate {FALCON_SYSTEM} switch"),
            ]
        );
    }

    #[tokio::test]
    async fn test_activate_darwin_without_the_helper_fails_before_touching_the_profile() {
        let (dir, deployer) = recording_deployer(1);

        let result = deployer
            .activate(
                &condor(),
                &StorePath::new(FALCON_SYSTEM.to_string()),
                ActivationMode::Switch,
                SystemType::Darwin,
            )
            .await;

        let Err(crate::error::SnowError::Deploy(error @ DeployError::DarwinHelperMissing { .. })) =
            result
        else {
            panic!("expected DarwinHelperMissing, got {result:?}");
        };
        let help = miette::Diagnostic::help(&error).unwrap().to_string();
        assert!(help.contains("darwinModules.default"), "{help}");
        assert!(help.contains("snowglobe.deploy.allowedUsers"), "{help}");
        assert_eq!(logged_commands(&dir), ["command -v snowglobe-activate"]);
    }

    #[tokio::test]
    async fn test_activate_stops_when_the_helper_check_fails() {
        let (dir, deployer) = recording_deployer(255);

        let result = deployer
            .activate(
                &condor(),
                &StorePath::new(CONDOR_SYSTEM.to_string()),
                ActivationMode::Switch,
                SystemType::NixOS,
            )
            .await;

        assert!(
            matches!(
                result,
                Err(crate::error::SnowError::Deploy(
                    DeployError::SshFailed { .. }
                ))
            ),
            "{result:?}"
        );
        assert_eq!(logged_commands(&dir), ["command -v snowglobe-activate"]);
    }

    #[tokio::test]
    async fn test_activate_with_different_modes() {
        let deployer = SshDeployBackend::new();
        let target = DeployTarget {
            user: Some("root".to_string()),
            hostname: "nonexistent.invalid".to_string(),
            port: None,
        };
        let store_path = StorePath::new("/nix/store/test-path".to_string());

        for mode in [
            ActivationMode::Switch,
            ActivationMode::Boot,
            ActivationMode::Test,
            ActivationMode::DryActivate,
        ] {
            let result = deployer
                .activate(&target, &store_path, mode, SystemType::NixOS)
                .await;
            assert!(result.is_err());
        }
    }

    use super::super::common::test_utils::{
        command_result, create_test_store_path, create_test_target_with_port,
    };

    fn create_test_backend() -> SshDeployBackend {
        SshDeployBackend::new().with_quiet()
    }

    fn create_test_target(hostname: &str, port: Option<u16>) -> DeployTarget {
        let mut target = create_test_target_with_port(hostname, port);
        target.user = Some("root".to_string());
        target
    }

    #[tokio::test]
    async fn test_activate_switch_attempts_profile_update_via_ssh() {
        let deployer = create_test_backend();
        let target = create_test_target("nonexistent.invalid", None);
        let store_path = create_test_store_path("/nix/store/test-system");

        let result = deployer
            .activate(
                &target,
                &store_path,
                ActivationMode::Switch,
                SystemType::NixOS,
            )
            .await;

        assert!(result.is_err());
        let err_string = format!("{:?}", result.unwrap_err());

        assert!(
            err_string.contains("profile") || err_string.contains("SshFailed"),
            "Expected error to mention profile update or SSH failure: {}",
            err_string
        );
    }

    #[tokio::test]
    async fn test_activate_boot_attempts_profile_update_via_ssh() {
        let deployer = create_test_backend();
        let target = create_test_target("nonexistent.invalid", None);
        let store_path = create_test_store_path("/nix/store/test-system");

        let result = deployer
            .activate(
                &target,
                &store_path,
                ActivationMode::Boot,
                SystemType::NixOS,
            )
            .await;

        assert!(result.is_err());
        let err_string = format!("{:?}", result.unwrap_err());

        assert!(
            err_string.contains("profile") || err_string.contains("SshFailed"),
            "Expected error to mention profile update or SSH failure: {}",
            err_string
        );
    }

    #[tokio::test]
    async fn test_activate_test_skips_profile_update_via_ssh() {
        let deployer = create_test_backend();
        let target = create_test_target("nonexistent.invalid", None);
        let store_path = create_test_store_path("/nix/store/test-system");

        let result = deployer
            .activate(
                &target,
                &store_path,
                ActivationMode::Test,
                SystemType::NixOS,
            )
            .await;

        assert!(result.is_err());
        let err_string = format!("{:?}", result.unwrap_err());

        assert!(
            err_string.contains("SshFailed")
                || err_string.contains("CommandFailed")
                || err_string.contains("DeployError"),
            "Expected SSH/activation error (not profile update): {}",
            err_string
        );
    }

    #[tokio::test]
    async fn test_activate_dry_activate_skips_profile_update_via_ssh() {
        let deployer = create_test_backend();
        let target = create_test_target("nonexistent.invalid", None);
        let store_path = create_test_store_path("/nix/store/test-system");

        let result = deployer
            .activate(
                &target,
                &store_path,
                ActivationMode::DryActivate,
                SystemType::NixOS,
            )
            .await;

        assert!(result.is_err());
        let err_string = format!("{:?}", result.unwrap_err());

        assert!(
            err_string.contains("SshFailed")
                || err_string.contains("CommandFailed")
                || err_string.contains("DeployError"),
            "Expected SSH/activation error: {}",
            err_string
        );
    }

    #[tokio::test]
    async fn test_activate_with_realistic_store_paths() {
        let deployer = create_test_backend();
        let target = create_test_target("hedgehog.example.com", Some(22));
        let store_path =
            create_test_store_path("/nix/store/abc123def456-nixos-system-hedgehog-24.05");

        let result = deployer
            .activate(
                &target,
                &store_path,
                ActivationMode::Switch,
                SystemType::NixOS,
            )
            .await;

        assert!(result.is_err());
        let err_string = format!("{:?}", result.unwrap_err());

        assert!(
            err_string.contains("profile") || err_string.contains("SshFailed"),
            "Expected SSH or profile error: {}",
            err_string
        );
    }

    fn fake_ssh_add_deployer(script: &str) -> (tempfile::TempDir, SshDeployBackend) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ssh-add");
        std::fs::write(&path, script).unwrap();
        let deployer = SshDeployBackend::new().with_fake_ssh_add(&path, Duration::from_secs(1));
        (dir, deployer)
    }

    #[tokio::test]
    async fn test_agent_is_not_checked_without_a_socket() {
        let (_dir, deployer) = fake_ssh_add_deployer("sleep 10");

        assert!(deployer.check_agent(None).await.is_ok());
    }

    #[tokio::test]
    async fn test_hung_agent_behind_the_socket_fails_the_check() {
        let (_dir, deployer) = fake_ssh_add_deployer("sleep 10");

        let result = deployer
            .check_agent(Some("/run/user/1000/ssh-agent.sock".into()))
            .await;

        assert!(matches!(
            result,
            Err(crate::error::SnowError::Deploy(
                DeployError::SshAgentNotResponding { seconds: 1 }
            ))
        ));
    }

    #[tokio::test]
    async fn test_unreachable_agent_does_not_fail_the_check() {
        let (_dir, deployer) = fake_ssh_add_deployer(
            "echo 'Error connecting to agent: Connection refused' >&2; exit 2",
        );

        let result = deployer
            .check_agent(Some("/home/alice/.ssh/ssh_auth_sock".into()))
            .await;

        assert!(result.is_ok());
    }
}
