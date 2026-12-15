//! Phases run in sequence. Within a phase each host advances independently.
//! A blocking failure skips later phases while peers finish their work.

mod config;
mod context;
mod hooks;
mod phase;
mod pipeline;
mod planning;
mod preflight;
mod results;
mod serial;

// Re-export public types
pub use config::{DeployConfiguration, DeployStrategy};
pub use context::DeployContext;
pub(crate) use phase::check_phase;
pub use phase::{is_name_char, ALL_HOSTS, NEVER, UNPHASED};
pub use results::{DeployResults, HostDeploymentResult, PhaseResult, PipelineStep, SkippedPhase};

use crate::error::Result;
use crate::host::HostMetadata;
use futures::stream::{FuturesUnordered, StreamExt};
use pipeline::execute_host_pipeline;
use serial::PhaseScheduler;
use std::collections::HashMap;

/// Helper to create SkippedPhase entries for all remaining phases
fn skip_remaining_phases(
    phases: &[String],
    current_idx: usize,
    by_phase: &HashMap<String, Vec<&HostMetadata>>,
) -> Vec<SkippedPhase> {
    phases[current_idx + 1..]
        .iter()
        .map(|phase| {
            let hostnames = by_phase
                .get(phase)
                .unwrap()
                .iter()
                .map(|h| h.name.clone())
                .collect();
            SkippedPhase {
                phase: phase.clone(),
                hostnames,
            }
        })
        .collect()
}

/// Run preflight, then deploy each phase until one has a blocking failure.
/// Host failures are recorded in the results, including skipped serial-group members.
///
/// # Example
///
/// ```no_run
/// use snowlib::{deploy, DeployConfiguration, DeployContext, Flake, SystemNixBackend, SshDeployBackend, SystemRebootBackend, HostMetadata};
/// use snowlib::observer::NoopObserver;
///
/// # async fn example(hosts: Vec<HostMetadata>) -> snowlib::Result<()> {
/// let flake = Flake::new(None)?;
/// let nix_backend = SystemNixBackend::new();
/// let deploy_backend = SshDeployBackend::new();
/// let reboot_backend = SystemRebootBackend::default();
/// let config = DeployConfiguration::default();
/// let observer = NoopObserver;
/// let deploy_ctx = DeployContext {
///     flake: &flake,
///     nix_backend: &nix_backend,
///     deploy_backend: &deploy_backend,
///     reboot_backend: &reboot_backend,
///     hook_backend: None,
///     config: &config,
///     observer: &observer,
/// };
///
/// let results = deploy(&deploy_ctx, hosts).await?;
/// # Ok(())
/// # }
/// ```
pub async fn deploy(
    deploy_ctx: &DeployContext<'_>,
    hosts: Vec<HostMetadata>,
) -> Result<DeployResults> {
    preflight::check_hosts_support_strategy(deploy_ctx, &hosts)?;
    preflight::check_local_hooks(deploy_ctx, &hosts)?;
    preflight::check_ssh_agent(deploy_ctx).await?;

    let by_phase = group_by_phase(&hosts, deploy_ctx.config.ignore_phases);
    let phases = sorted_phases(&by_phase);

    let mut executed_phases = Vec::new();
    let mut skipped_phases = Vec::new();

    for (idx, phase) in phases.iter().enumerate() {
        let phase_hosts = by_phase.get(phase).unwrap();

        let hostnames: Vec<String> = phase_hosts.iter().map(|h| h.name.clone()).collect();

        deploy_ctx.observer.on_phase_start(phase, &hostnames);

        let phase_result = execute_phase(deploy_ctx, phase, phase_hosts).await;
        deploy_ctx.observer.on_phase_complete(&phase_result);
        let phase_passed = !phase_result.has_blocking_failure();
        executed_phases.push(phase_result);

        if !phase_passed {
            skipped_phases = skip_remaining_phases(&phases, idx, &by_phase);
            break;
        }
    }

    Ok(DeployResults {
        phases: executed_phases,
        skipped_phases,
    })
}

async fn execute_phase(
    deploy_ctx: &DeployContext<'_>,
    phase: &str,
    phase_hosts: &[&HostMetadata],
) -> PhaseResult {
    let started = std::time::Instant::now();
    let mut sorted_hosts = phase_hosts.to_vec();
    sorted_hosts.sort_by(|a, b| a.name.cmp(&b.name));
    let scheduler = PhaseScheduler::new(deploy_ctx.config.concurrency, &sorted_hosts);
    let hosts = sorted_hosts
        .into_iter()
        .map(|host| execute_host_pipeline(deploy_ctx, host, &scheduler))
        .collect::<FuturesUnordered<_>>()
        .collect()
        .await;

    PhaseResult {
        phase: phase.to_string(),
        hosts,
        duration: started.elapsed(),
    }
}

/// The phases a deployment of `hosts` runs, in order, each with its hosts' names
pub fn phases(hosts: &[HostMetadata], ignore_phases: bool) -> Vec<(String, Vec<String>)> {
    let by_phase = group_by_phase(hosts, ignore_phases);
    sorted_phases(&by_phase)
        .into_iter()
        .map(|phase| {
            let mut names: Vec<String> = by_phase[&phase].iter().map(|h| h.name.clone()).collect();
            names.sort();
            (phase, names)
        })
        .collect()
}

fn group_by_phase(
    hosts: &[HostMetadata],
    ignore_phases: bool,
) -> HashMap<String, Vec<&HostMetadata>> {
    let mut by_phase: HashMap<String, Vec<&HostMetadata>> = HashMap::new();

    for host in hosts {
        let phase = if ignore_phases {
            ALL_HOSTS.to_string()
        } else {
            host.phase.clone().unwrap_or_else(|| UNPHASED.to_string())
        };
        by_phase.entry(phase).or_default().push(host);
    }

    by_phase
}

fn sorted_phases(by_phase: &HashMap<String, Vec<&HostMetadata>>) -> Vec<String> {
    let mut phases: Vec<String> = by_phase.keys().cloned().collect();
    phases.sort_by(|a, b| phase::run_order(a, b));
    phases
}

#[cfg(test)]
mod tests;
