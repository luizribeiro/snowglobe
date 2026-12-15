use crate::backends::deploy::DeployBackend;
use crate::backends::hook::HookBackend;
use crate::backends::nix::NixBackend;
use crate::backends::reboot::RebootBackend;
use crate::deploy::config::DeployConfiguration;
use crate::nix::Flake;
use crate::observer::DeployObserver;

/// The flake, settings, backends and observer shared by all hosts in a deployment.
pub struct DeployContext<'a> {
    pub flake: &'a Flake,
    pub nix_backend: &'a dyn NixBackend,
    pub deploy_backend: &'a dyn DeployBackend,
    pub reboot_backend: &'a dyn RebootBackend,
    pub config: &'a DeployConfiguration,
    pub observer: &'a dyn DeployObserver,
    /// `None` disables hook execution.
    pub hook_backend: Option<&'a dyn HookBackend>,
}
