use super::NixBackend;
use crate::error::{NixError, Result};
use crate::host::{Host, HostMetadata};
use crate::nix::{Flake, StorePath, SystemType};
use crate::process::OutputMode;
use crate::reboot::RebootPolicy;
use async_trait::async_trait;
use std::collections::HashMap;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct MockNixBackend {
    hosts: Vec<String>,
    build_failures: Vec<String>,
    build_delays: HashMap<String, Duration>,
}

impl MockNixBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_hosts(mut self, names: &[&str]) -> Self {
        self.hosts = names.iter().map(|name| name.to_string()).collect();
        self
    }

    pub fn with_build_failures(mut self, failures: Vec<String>) -> Self {
        self.build_failures = failures;
        self
    }

    pub fn with_build_delays(mut self, delays: HashMap<String, Duration>) -> Self {
        self.build_delays = delays;
        self
    }
}

#[async_trait]
impl NixBackend for MockNixBackend {
    async fn list_hosts(
        &self,
        _: &Flake,
        system_type: SystemType,
        _: Option<&str>,
    ) -> Result<Vec<Host>> {
        Ok(match system_type {
            SystemType::NixOS => self
                .hosts
                .iter()
                .map(|name| Host { name: name.clone() })
                .collect(),
            SystemType::Darwin => Vec::new(),
        })
    }

    async fn get_host_metadata(
        &self,
        _: &Flake,
        host: &str,
        system_type: SystemType,
    ) -> Result<HostMetadata> {
        Ok(HostMetadata {
            name: host.to_string(),
            phase: Some("production".to_string()),
            tags: vec![],
            fqdn: Some(format!("{host}.example.com")),
            reboot_policy: RebootPolicy::Auto,
            system_type,
            system: None,
            serial_group: None,
            ssh_port: None,
            optional: false,
            ignored_failed_units: Vec::new(),
            hooks: Vec::new(),
        })
    }

    async fn build_host(
        &self,
        _: &Flake,
        host: &str,
        _: SystemType,
        _: OutputMode,
    ) -> Result<StorePath> {
        if let Some(delay) = self.build_delays.get(host) {
            tokio::time::sleep(*delay).await;
        }
        if self.build_failures.iter().any(|name| name == host) {
            return Err(NixError::BuildFailed {
                host: host.to_string(),
                stderr: "Mock build failure".to_string(),
            }
            .into());
        }
        Ok(StorePath::new(format!("/nix/store/mock-{host}")))
    }
}
