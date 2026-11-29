use crate::error::{DeployError, Result};
use crate::nix::{ActivationMode, StorePath, SystemType};
use crate::process::OutputMode;
use crate::ssh_options::{run_bounded, PROBE_TIMEOUT};
use crate::sudo::{Prompts, Sudo};
use async_trait::async_trait;
use std::path::Path;
use std::sync::Arc;

use super::{
    activation_mode_to_string, check_mode_supported, run_as_root, should_update_profile, stdout_of,
    store_path_from_resolved, DeployBackend, DeployTarget, HostSystems, CURRENT_SYSTEM_LINK,
    SYSTEM_PROFILE_LINK,
};

/// Local deployment backend for rebuilding the current host
///
/// Unlike SshDeployBackend which deploys to remote hosts over SSH,
/// LocalDeployBackend operates on the local machine directly.
pub struct LocalDeployBackend {
    /// Output mode for subprocess operations
    pub output_mode: OutputMode,
    sudo: Arc<Sudo>,
}

fn store_path_at(link: &Path, host: &str) -> Result<StorePath> {
    let resolved = std::fs::canonicalize(link).map_err(|e| DeployError::Failed {
        host: host.to_string(),
        source: e,
    })?;
    store_path_from_resolved(host, &link.to_string_lossy(), &resolved.to_string_lossy())
}

impl LocalDeployBackend {
    pub fn new(sudo: Arc<Sudo>) -> Self {
        Self {
            output_mode: OutputMode::Inherit,
            sudo,
        }
    }

    pub fn with_output_mode(mut self, mode: OutputMode) -> Self {
        self.output_mode = mode;
        self
    }

    pub fn with_quiet(self) -> Self {
        self.with_output_mode(OutputMode::Capture)
    }

    async fn run_as_root(
        &self,
        host: &str,
        command: &[&str],
        prompts: Prompts,
        doing: &str,
    ) -> Result<()> {
        run_as_root(&self.sudo, host, command, self.output_mode, prompts, doing).await?;
        Ok(())
    }
}

#[async_trait]
impl DeployBackend for LocalDeployBackend {
    async fn copy_closure(&self, _target: &DeployTarget, _store_path: &StorePath) -> Result<()> {
        Ok(())
    }

    async fn host_systems(&self, target: &DeployTarget) -> Result<HostSystems> {
        Ok(HostSystems {
            running: store_path_at(Path::new(CURRENT_SYSTEM_LINK), &target.hostname)?,
            next_boot: store_path_at(Path::new(SYSTEM_PROFILE_LINK), &target.hostname)?,
        })
    }

    async fn inspect(
        &self,
        target: &DeployTarget,
        program: &str,
        args: &[String],
    ) -> Result<String> {
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let result = run_bounded(program, &arg_refs, PROBE_TIMEOUT)
            .await
            .map_err(|source| DeployError::Failed {
                host: target.hostname.clone(),
                source,
            })?;
        stdout_of(&target.hostname, program, args, &result)
    }

    async fn activate(
        &self,
        target: &DeployTarget,
        store_path: &StorePath,
        mode: ActivationMode,
        system_type: SystemType,
    ) -> Result<()> {
        check_mode_supported(mode, [(target.hostname.as_str(), system_type)])?;

        // Create system profile generation for rollback support (persistent modes only)
        if should_update_profile(mode) {
            let set_profile = [
                "nix-env",
                "--profile",
                "/nix/var/nix/profiles/system",
                "--set",
                store_path.as_str(),
            ];
            self.run_as_root(
                &target.hostname,
                &set_profile,
                Prompts::Never,
                "update system profile",
            )
            .await?;
        }

        let (activation, prompts, doing) = match system_type {
            SystemType::NixOS => (
                vec![
                    format!("{}/bin/switch-to-configuration", store_path.as_str()),
                    activation_mode_to_string(mode).to_string(),
                ],
                Prompts::Never,
                "execute switch-to-configuration",
            ),
            // Homebrew's bundle step runs sudo itself for casks that need root
            SystemType::Darwin => (
                vec![format!("{}/activate", store_path.as_str())],
                Prompts::Maybe,
                "execute activate script",
            ),
        };
        let activation: Vec<&str> = activation.iter().map(String::as_str).collect();
        self.run_as_root(&target.hostname, &activation, prompts, doing)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_store_path_at_missing_link_fails() {
        let dir = tempfile::tempdir().unwrap();

        let err = store_path_at(&dir.path().join("current-system"), "localhost").unwrap_err();

        assert!(matches!(
            err,
            crate::error::SnowError::Deploy(DeployError::Failed { .. })
        ));
    }

    #[test]
    fn test_store_path_at_rejects_link_outside_nix_store() {
        let dir = tempfile::tempdir().unwrap();
        let system = dir.path().join("system");
        std::fs::create_dir(&system).unwrap();
        let link = dir.path().join("current-system");
        std::os::unix::fs::symlink(&system, &link).unwrap();

        let err = store_path_at(&link, "localhost").unwrap_err();

        assert!(format!("{:?}", err).contains("not a Nix store path"));
    }

    #[tokio::test]
    async fn test_copy_closure_is_noop() {
        let (_sudo, backend) = create_test_backend();
        let target = DeployTarget {
            user: None,
            hostname: "localhost".to_string(),
            port: None,
        };
        let store_path = StorePath::new("/nix/store/fake-path".to_string());

        let result = backend.copy_closure(&target, &store_path).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_activate_nonexistent_path() {
        let (_sudo, backend) = create_test_backend();
        let target = DeployTarget {
            user: None,
            hostname: "localhost".to_string(),
            port: None,
        };
        let store_path = StorePath::new("/nix/store/nonexistent-path".to_string());

        let result = backend
            .activate(
                &target,
                &store_path,
                ActivationMode::Switch,
                SystemType::detect_current(),
            )
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        let err_string = format!("{:?}", err);

        assert!(
            err_string.contains("DeployError") || err_string.contains("Failed"),
            "Error should indicate deployment failure: {}",
            err_string
        );
    }

    #[tokio::test]
    #[cfg(target_os = "macos")]
    async fn test_activate_darwin_rejects_modes_other_than_switch() {
        let (_sudo, backend) = create_test_backend();
        let target = DeployTarget {
            user: None,
            hostname: "localhost".to_string(),
            port: None,
        };
        let store_path = StorePath::new("/nix/store/test-darwin-system".to_string());

        for mode in [
            ActivationMode::Boot,
            ActivationMode::Test,
            ActivationMode::DryActivate,
        ] {
            let result = backend
                .activate(&target, &store_path, mode, SystemType::detect_current())
                .await;

            assert!(
                matches!(
                    result,
                    Err(crate::error::SnowError::Deploy(
                        DeployError::DarwinOnlySwitches { .. }
                    ))
                ),
                "{mode:?}: {result:?}"
            );
        }
    }

    use super::super::common::test_utils::{create_test_store_path, create_test_target};

    use crate::sudo::test_utils::FakeSudo;

    /// Leaves out the session's own checks
    fn commands_run(sudo: &FakeSudo) -> Vec<String> {
        sudo.calls()
            .into_iter()
            .filter(|call| call != "-n -v")
            .collect()
    }

    #[tokio::test]
    async fn test_inspect_returns_what_the_command_prints() {
        let (_sudo, backend) = create_test_backend();

        let printed = backend
            .inspect(
                &create_test_target("bravo"),
                "printf",
                &["Id=stale-job.service".to_string()],
            )
            .await
            .unwrap();

        assert_eq!(printed, "Id=stale-job.service");
    }

    #[tokio::test]
    async fn test_inspect_fails_when_the_command_fails() {
        let (_sudo, backend) = create_test_backend();

        let error = backend
            .inspect(&create_test_target("bravo"), "false", &[])
            .await
            .unwrap_err();

        assert!(error.to_string().contains("Command failed on host 'bravo'"));
    }

    /// Its sudo fails every command, as running the made-up store paths would
    fn create_test_backend() -> (FakeSudo, LocalDeployBackend) {
        let sudo = FakeSudo::new().with("fails");
        let backend = LocalDeployBackend::new(sudo.session()).with_quiet();
        (sudo, backend)
    }

    #[tokio::test]
    #[cfg(not(target_os = "macos"))]
    async fn test_switch_sets_the_profile_then_switches_through_sudo() {
        let sudo = FakeSudo::new().with("pretends");
        let backend = LocalDeployBackend::new(sudo.session()).with_quiet();
        let system = create_test_store_path("/nix/store/36vm-nixos-system-bravo");

        backend
            .activate(
                &create_test_target("bravo"),
                &system,
                ActivationMode::Switch,
                SystemType::detect_current(),
            )
            .await
            .unwrap();

        assert_eq!(
            commands_run(&sudo),
            vec![
                "-n nix-env --profile /nix/var/nix/profiles/system --set /nix/store/36vm-nixos-system-bravo",
                "-n /nix/store/36vm-nixos-system-bravo/bin/switch-to-configuration switch",
            ]
        );
    }

    #[tokio::test]
    #[cfg(not(target_os = "macos"))]
    async fn test_failed_profile_update_skips_the_switch() {
        let (sudo, backend) = create_test_backend();
        let system = create_test_store_path("/nix/store/36vm-nixos-system-bravo");

        let error = backend
            .activate(
                &create_test_target("bravo"),
                &system,
                ActivationMode::Boot,
                SystemType::detect_current(),
            )
            .await
            .unwrap_err();

        assert!(error.to_string().contains("Command failed on host 'bravo'"));
        assert!(!sudo
            .calls()
            .iter()
            .any(|call| call.contains("switch-to-configuration")));
    }

    /// What the terminal saw while the backend switched to `system_type`,
    /// and the commands sudo ran
    async fn switch_on_terminal(system_type: SystemType) -> (Vec<String>, Vec<String>) {
        let sudo = FakeSudo::new().with("pretends");
        let (session, pauses) = sudo.session_on_terminal();
        let backend = LocalDeployBackend::new(session).with_quiet();
        let system = create_test_store_path("/nix/store/36vm-system-bravo");

        backend
            .activate(
                &create_test_target("bravo"),
                &system,
                ActivationMode::Switch,
                system_type,
            )
            .await
            .unwrap();

        let seen = pauses.0.lock().clone();
        (seen, commands_run(&sudo))
    }

    #[tokio::test]
    async fn test_darwin_activation_hands_over_the_terminal() {
        let (pauses, commands) = switch_on_terminal(SystemType::Darwin).await;

        assert_eq!(pauses, vec!["pause Command", "resume"]);
        assert_eq!(
            commands.last().unwrap(),
            "-n /nix/store/36vm-system-bravo/activate"
        );
    }

    #[tokio::test]
    async fn test_nixos_activation_keeps_the_view() {
        let (pauses, commands) = switch_on_terminal(SystemType::NixOS).await;

        assert!(pauses.is_empty());
        assert_eq!(
            commands.last().unwrap(),
            "-n /nix/store/36vm-system-bravo/bin/switch-to-configuration switch"
        );
    }

    #[tokio::test]
    #[cfg(not(target_os = "macos"))]
    async fn test_activate_nixos_uses_switch_to_configuration() {
        let (_sudo, backend) = create_test_backend();
        let target = create_test_target("localhost");
        let store_path = create_test_store_path("/nix/store/nonexistent-nixos-system");

        let result = backend
            .activate(
                &target,
                &store_path,
                ActivationMode::Test,
                SystemType::detect_current(),
            )
            .await;

        assert!(result.is_err());
        let err = result.unwrap_err();

        let err_display = err.to_string();
        let err_debug = format!("{:?}", err);

        let contains_switch_to_config = err_display.contains("switch-to-configuration")
            || err_debug.contains("switch-to-configuration");

        assert!(
            contains_switch_to_config,
            "NixOS should try to use switch-to-configuration. Display: {}, Debug: {}",
            err_display, err_debug
        );
    }

    #[tokio::test]
    #[cfg(not(target_os = "macos"))]
    async fn test_activate_switch_attempts_profile_update_on_nixos() {
        let (_sudo, backend) = create_test_backend();
        let target = create_test_target("localhost");
        let store_path = create_test_store_path("/nix/store/test-system");

        let result = backend
            .activate(
                &target,
                &store_path,
                ActivationMode::Switch,
                SystemType::detect_current(),
            )
            .await;

        assert!(result.is_err());
        let err_string = format!("{:?}", result.unwrap_err());

        assert!(
            err_string.contains("profile"),
            "Expected error to mention profile update: {}",
            err_string
        );
    }

    #[tokio::test]
    #[cfg(not(target_os = "macos"))]
    async fn test_activate_boot_attempts_profile_update_on_nixos() {
        let (_sudo, backend) = create_test_backend();
        let target = create_test_target("localhost");
        let store_path = create_test_store_path("/nix/store/test-system");

        let result = backend
            .activate(
                &target,
                &store_path,
                ActivationMode::Boot,
                SystemType::detect_current(),
            )
            .await;

        assert!(result.is_err());
        let err_string = format!("{:?}", result.unwrap_err());

        assert!(
            err_string.contains("profile"),
            "Expected error to mention profile update: {}",
            err_string
        );
    }

    #[tokio::test]
    #[cfg(not(target_os = "macos"))]
    async fn test_activate_test_skips_profile_update_on_nixos() {
        let (sudo, backend) = create_test_backend();
        let target = create_test_target("localhost");
        let store_path = create_test_store_path("/nix/store/test-system");

        let result = backend
            .activate(
                &target,
                &store_path,
                ActivationMode::Test,
                SystemType::detect_current(),
            )
            .await;
        assert_eq!(
            commands_run(&sudo),
            vec!["-n /nix/store/test-system/bin/switch-to-configuration test"]
        );

        assert!(result.is_err());
        let err_string = format!("{:?}", result.unwrap_err());

        assert!(
            err_string.contains("switch-to-configuration"),
            "Expected error to mention switch-to-configuration (not profile update): {}",
            err_string
        );

        assert!(
            !err_string.contains("nix-env") && !err_string.contains("update system profile"),
            "Test mode should skip profile update: {}",
            err_string
        );
    }

    #[tokio::test]
    #[cfg(not(target_os = "macos"))]
    async fn test_activate_dry_activate_skips_profile_update_on_nixos() {
        let (sudo, backend) = create_test_backend();
        let target = create_test_target("localhost");
        let store_path = create_test_store_path("/nix/store/test-system");

        let result = backend
            .activate(
                &target,
                &store_path,
                ActivationMode::DryActivate,
                SystemType::detect_current(),
            )
            .await;
        assert_eq!(
            commands_run(&sudo),
            vec!["-n /nix/store/test-system/bin/switch-to-configuration dry-activate"]
        );

        assert!(result.is_err());
        let err_string = format!("{:?}", result.unwrap_err());

        assert!(
            err_string.contains("switch-to-configuration"),
            "Expected error to mention switch-to-configuration: {}",
            err_string
        );

        assert!(
            !err_string.contains("nix-env") && !err_string.contains("update system profile"),
            "DryActivate mode should skip profile update: {}",
            err_string
        );
    }

    #[tokio::test]
    #[cfg(not(target_os = "macos"))]
    async fn test_activate_with_realistic_store_paths() {
        let (_sudo, backend) = create_test_backend();
        let target = create_test_target("hedgehog");
        let store_path =
            create_test_store_path("/nix/store/abc123def456-nixos-system-hedgehog-24.05");

        let result = backend
            .activate(
                &target,
                &store_path,
                ActivationMode::Switch,
                SystemType::detect_current(),
            )
            .await;

        assert!(result.is_err());
        let err_string = format!("{:?}", result.unwrap_err());

        assert!(
            err_string.contains("profile"),
            "Expected error to mention profile update: {}",
            err_string
        );
    }

    #[tokio::test]
    #[cfg(target_os = "macos")]
    async fn test_activate_switch_attempts_profile_update_on_darwin() {
        let (_sudo, backend) = create_test_backend();
        let target = create_test_target("localhost");
        let store_path = create_test_store_path("/nix/store/test-darwin-system");

        let result = backend
            .activate(
                &target,
                &store_path,
                ActivationMode::Switch,
                SystemType::detect_current(),
            )
            .await;

        assert!(result.is_err());
        let err_string = format!("{:?}", result.unwrap_err());

        assert!(
            err_string.contains("profile"),
            "Darwin should attempt profile update: {}",
            err_string
        );
    }
}
