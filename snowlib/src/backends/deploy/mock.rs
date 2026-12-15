use super::{DeployBackend, DeployTarget, HostSystems};
use crate::error::Result;
use crate::nix::{ActivationMode, StorePath, SystemType};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Mutex;

fn to_strings(units: &[&str]) -> Vec<String> {
    units.iter().map(|unit| unit.to_string()).collect()
}

#[derive(Debug, Default)]
pub struct MockDeployBackend {
    /// List of hostnames that should fail during copy only
    copy_failures: Vec<String>,
    /// List of hostnames that should fail during activate only
    activate_failures: Vec<String>,
    copies: Mutex<Vec<String>>,
    activations: Mutex<Vec<(String, ActivationMode, SystemType)>>,
    agent_hangs: bool,
    /// Systems per target hostname; hosts not listed run a system no build matches
    host_systems: HashMap<String, HostSystems>,
    host_systems_failures: Vec<String>,
    host_systems_timeouts: Vec<String>,
    /// Units failing before activation per target hostname
    failing_units: HashMap<String, Vec<String>>,
    unreadable_failing_units: Vec<String>,
    failing_units_reads: Mutex<usize>,
    /// stderr of an activation that exits 4, per target hostname
    switch_stderr: HashMap<String, String>,
}

impl MockDeployBackend {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many copies to the target `hostname` were attempted
    pub fn copy_count(&self, hostname: &str) -> usize {
        self.copies
            .lock()
            .unwrap()
            .iter()
            .filter(|h| *h == hostname)
            .count()
    }

    pub fn activations_for(&self, hostname: &str) -> Vec<(ActivationMode, SystemType)> {
        self.activations
            .lock()
            .unwrap()
            .iter()
            .filter(|(host, _, _)| host == hostname)
            .map(|(_, mode, system)| (*mode, *system))
            .collect()
    }

    /// Fails preflight the way a hung ssh-agent does
    pub fn with_hung_agent(mut self) -> Self {
        self.agent_hangs = true;
        self
    }

    /// Set copy failures
    pub fn with_copy_failures(mut self, hostnames: Vec<String>) -> Self {
        self.copy_failures = hostnames;
        self
    }

    /// Set the running and boot-next systems of each target hostname
    pub fn with_host_systems(mut self, systems: HashMap<String, HostSystems>) -> Self {
        self.host_systems = systems;
        self
    }

    /// Hosts whose installed systems can't be read
    pub fn with_host_systems_failures(mut self, hostnames: Vec<String>) -> Self {
        self.host_systems_failures = hostnames;
        self
    }

    /// Hosts whose installed-systems probe times out, as with a hung ssh-agent
    pub fn with_host_systems_timeouts(mut self, hostnames: Vec<String>) -> Self {
        self.host_systems_timeouts = hostnames;
        self
    }

    /// Units failing on `hostname` before activation
    pub fn with_failing_units(mut self, hostname: &str, units: &[&str]) -> Self {
        self.failing_units
            .insert(hostname.to_string(), to_strings(units));
        self
    }

    /// Reading the units failing on `hostname` fails
    pub fn with_unreadable_failing_units(mut self, hostname: &str) -> Self {
        self.unreadable_failing_units.push(hostname.to_string());
        self
    }

    /// How many times the units failing on any host were read
    pub fn failing_units_reads(&self) -> usize {
        *self.failing_units_reads.lock().unwrap()
    }

    /// Activating `hostname` exits 4, as switch-to-configuration does when `units` fail
    pub fn with_units_failing_activation(self, hostname: &str, units: &[&str]) -> Self {
        let stderr = format!("warning: the following units failed: {}", units.join(", "));
        self.with_switch_stderr(hostname, &stderr)
    }

    /// Activating `hostname` exits 4, printing `stderr`
    pub fn with_switch_stderr(mut self, hostname: &str, stderr: &str) -> Self {
        self.switch_stderr
            .insert(hostname.to_string(), stderr.to_string());
        self
    }

    /// Set activate failures
    pub fn with_activate_failures(mut self, hostnames: Vec<String>) -> Self {
        self.activate_failures = hostnames;
        self
    }
}

#[async_trait]
impl DeployBackend for MockDeployBackend {
    async fn preflight(&self) -> Result<()> {
        if self.agent_hangs {
            return Err(crate::error::DeployError::SshAgentNotResponding {
                seconds: crate::ssh_options::AGENT_CHECK_TIMEOUT.as_secs(),
            }
            .into());
        }
        Ok(())
    }

    async fn copy_closure(&self, target: &DeployTarget, _store_path: &StorePath) -> Result<()> {
        self.copies.lock().unwrap().push(target.hostname.clone());

        if self.copy_failures.contains(&target.hostname) {
            return Err(crate::error::DeployError::Failed {
                host: target.hostname.clone(),
                source: std::io::Error::other("Mock: copy_closure failed"),
            }
            .into());
        }

        Ok(())
    }

    async fn host_systems(&self, target: &DeployTarget) -> Result<HostSystems> {
        if self.host_systems_timeouts.contains(&target.hostname) {
            return Err(crate::error::DeployError::SshFailed {
                destination: target.hostname.clone(),
                source: std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "The ssh command did not finish within 60s",
                ),
            }
            .into());
        }
        if self.host_systems_failures.contains(&target.hostname) {
            return Err(crate::error::DeployError::Failed {
                host: target.hostname.clone(),
                source: std::io::Error::other("Mock: host_systems failed"),
            }
            .into());
        }
        Ok(self
            .host_systems
            .get(&target.hostname)
            .cloned()
            .unwrap_or_else(|| {
                HostSystems::both(StorePath::new(format!(
                    "/nix/store/mock-running-{}",
                    target.hostname
                )))
            }))
    }

    async fn inspect(&self, _: &DeployTarget, _: &str, _: &[String]) -> Result<String> {
        Ok(String::new())
    }

    async fn failing_units(&self, target: &DeployTarget) -> Result<Vec<String>> {
        *self.failing_units_reads.lock().unwrap() += 1;
        if self.unreadable_failing_units.contains(&target.hostname) {
            return Err(crate::error::DeployError::Failed {
                host: target.hostname.clone(),
                source: std::io::Error::other("Mock: failing units unreadable"),
            }
            .into());
        }
        Ok(self
            .failing_units
            .get(&target.hostname)
            .cloned()
            .unwrap_or_default())
    }

    async fn activate(
        &self,
        target: &DeployTarget,
        _store_path: &StorePath,
        mode: ActivationMode,
        system_type: SystemType,
    ) -> Result<()> {
        self.activations
            .lock()
            .unwrap()
            .push((target.hostname.clone(), mode, system_type));

        if let Some(stderr) = self.switch_stderr.get(&target.hostname) {
            return Err(crate::error::DeployError::CommandFailed {
                host: target.hostname.clone(),
                command: "sudo switch-to-configuration switch".to_string(),
                exit_code: 4,
                stderr: stderr.clone(),
                stdout: String::new(),
            }
            .into());
        }

        if self.activate_failures.contains(&target.hostname) {
            return Err(crate::error::DeployError::Failed {
                host: target.hostname.clone(),
                source: std::io::Error::other("Mock: activation failed"),
            }
            .into());
        }

        Ok(())
    }
}
