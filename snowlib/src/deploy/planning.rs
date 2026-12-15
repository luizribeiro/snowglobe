use super::{DeployConfiguration, DeployStrategy};
use crate::backends::deploy::DeployTarget;
use crate::backends::reboot::RebootBackend;
use crate::error::{DeployError, Result};
use crate::host::HostMetadata;
use crate::nix::{ActivationMode, StorePath, SystemType};
use crate::reboot::RebootPolicy;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Plan {
    pub mode: ActivationMode,
    pub reboot: bool,
}

impl Plan {
    fn activate(mode: ActivationMode) -> Self {
        Self {
            mode,
            reboot: false,
        }
    }
}

/// Plan after copying the closure, before any disruptive hooks.
pub(super) async fn plan_host(
    host: &HostMetadata,
    target: &DeployTarget,
    system: &StorePath,
    detector: &dyn RebootBackend,
    config: &DeployConfiguration,
) -> Result<Plan> {
    if let Some(mode) = config.strategy.fixed_activation_mode() {
        return Ok(Plan::activate(mode));
    }
    if host.system_type == SystemType::Darwin {
        return Ok(Plan::activate(ActivationMode::Switch));
    }

    let boot = Plan {
        mode: ActivationMode::Boot,
        reboot: config.allow_reboot,
    };
    let switching = config.strategy == DeployStrategy::Switch;
    let forced = switching && config.force;
    if !forced {
        match host.reboot_policy {
            RebootPolicy::Never => return Ok(Plan::activate(ActivationMode::Boot)),
            RebootPolicy::Always => return Ok(boot),
            RebootPolicy::Auto => {}
        }
    }

    // --force overrides the recommendation, but a failed probe still fails the host.
    let check = detector.check_reboot_required(target, system).await?;
    if forced || !check.is_required() {
        return Ok(Plan::activate(ActivationMode::Switch));
    }
    if switching {
        return Err(DeployError::Failed {
            host: host.name.clone(),
            source: std::io::Error::other(check.summary()),
        }
        .into());
    }
    Ok(boot)
}
