use super::*;
use crate::backends::reboot::{MockRebootBackend, RebootReason};
use crate::deploy::planning::{plan_host, Plan};

async fn plan(
    policy: RebootPolicy,
    system_type: SystemType,
    config: &DeployConfiguration,
    detector: &MockRebootBackend,
) -> Result<Plan> {
    let mut host = make_host_metadata("bravo", None, policy);
    host.system_type = system_type;
    let target = host.deploy_target(None)?;
    plan_host(
        &host,
        &target,
        &mock_built_system("bravo"),
        detector,
        config,
    )
    .await
}

#[tokio::test]
async fn fixed_modes_and_darwin_do_not_probe() {
    let detector = MockRebootBackend::new().with_failed_check();
    for policy in [
        RebootPolicy::Auto,
        RebootPolicy::Always,
        RebootPolicy::Never,
    ] {
        for (strategy, system, mode) in [
            (
                DeployStrategy::DryRun,
                SystemType::NixOS,
                ActivationMode::DryActivate,
            ),
            (
                DeployStrategy::Boot,
                SystemType::NixOS,
                ActivationMode::Boot,
            ),
            (
                DeployStrategy::Test,
                SystemType::NixOS,
                ActivationMode::Test,
            ),
            (
                DeployStrategy::Auto,
                SystemType::Darwin,
                ActivationMode::Switch,
            ),
            (
                DeployStrategy::Switch,
                SystemType::Darwin,
                ActivationMode::Switch,
            ),
        ] {
            let config = create_deploy_config(strategy, 1);
            let actual = plan(policy.clone(), system, &config, &detector)
                .await
                .unwrap();
            assert_eq!(
                actual,
                Plan {
                    mode,
                    reboot: false
                },
                "{strategy:?} {policy:?}"
            );
        }
    }
}

#[tokio::test]
async fn explicit_policies_take_precedence_without_probing() {
    let detector = MockRebootBackend::new().with_failed_check();
    for strategy in [DeployStrategy::Auto, DeployStrategy::Switch] {
        for allow_reboot in [true, false] {
            let config = DeployConfiguration {
                allow_reboot,
                ..create_deploy_config(strategy, 1)
            };
            for (policy, reboot) in [
                (RebootPolicy::Always, allow_reboot),
                (RebootPolicy::Never, false),
            ] {
                let actual = plan(policy, SystemType::NixOS, &config, &detector)
                    .await
                    .unwrap();
                assert_eq!(
                    actual,
                    Plan {
                        mode: ActivationMode::Boot,
                        reboot
                    }
                );
            }
        }
    }
}

#[tokio::test]
async fn auto_policy_uses_the_check_and_blocks_unsafe_switches() {
    let config = create_deploy_config(DeployStrategy::Auto, 1);
    let changed = MockRebootBackend::new().with_reboot_required(HashMap::from([(
        "bravo".to_string(),
        RebootReason::InitrdChanged {
            old: "old".to_string(),
            new: "new".to_string(),
        },
    )]));
    assert_eq!(
        plan(RebootPolicy::Auto, SystemType::NixOS, &config, &changed)
            .await
            .unwrap(),
        Plan {
            mode: ActivationMode::Boot,
            reboot: true
        }
    );
    for allow_reboot in [true, false] {
        let config = DeployConfiguration {
            allow_reboot,
            ..create_deploy_config(DeployStrategy::Switch, 1)
        };
        let error = plan(RebootPolicy::Auto, SystemType::NixOS, &config, &changed)
            .await
            .unwrap_err();
        assert!(
            crate::error::error_chain(&error).contains("initrd"),
            "{error}"
        );
    }

    for strategy in [DeployStrategy::Auto, DeployStrategy::Switch] {
        let config = create_deploy_config(strategy, 1);
        let actual = plan(
            RebootPolicy::Auto,
            SystemType::NixOS,
            &config,
            &MockRebootBackend::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            actual,
            Plan {
                mode: ActivationMode::Switch,
                reboot: false
            }
        );
    }
}

#[tokio::test]
async fn force_overrides_policy_and_the_recommendation_but_propagates_probe_errors() {
    let config = DeployConfiguration {
        force: true,
        ..create_deploy_config(DeployStrategy::Switch, 1)
    };
    let changed = MockRebootBackend::new()
        .with_reboot_required(HashMap::from([("bravo".to_string(), RebootReason::Policy)]));
    let failed = MockRebootBackend::new().with_failed_check();
    for policy in [
        RebootPolicy::Never,
        RebootPolicy::Always,
        RebootPolicy::Auto,
    ] {
        let actual = plan(policy.clone(), SystemType::NixOS, &config, &changed)
            .await
            .unwrap();
        assert_eq!(
            actual,
            Plan {
                mode: ActivationMode::Switch,
                reboot: false
            }
        );
        let error = plan(policy, SystemType::NixOS, &config, &failed)
            .await
            .unwrap_err();
        assert!(
            crate::error::error_chain(&error).contains("probe failed"),
            "{error}"
        );
    }
}
