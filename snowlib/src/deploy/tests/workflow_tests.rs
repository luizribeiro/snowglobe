//! Full workflow integration tests for deploy()

use super::*;

use crate::backends::reboot::{MockRebootBackend, RebootReason};

#[tokio::test]
async fn each_host_builds_copies_and_activates_in_order_within_the_phase() {
    let run = DeployHarness {
        config: create_deploy_config(DeployStrategy::Switch, 2),
        ..DeployHarness::new()
    }
    .run(vec![
        make_host_metadata("web1", Some("web"), RebootPolicy::Never),
        make_host_metadata("web2", Some("web"), RebootPolicy::Never),
    ])
    .await;
    assert_eq!(run.results.success_count(), 2);
    assert_eq!(run.results.failure_count(), 0);
    let start = position(&run, "phase_start:web:2");
    let end = position(&run, "phase_complete:web:ok");
    for host in ["web1", "web2"] {
        // The two hosts can interleave, but each one must finish a step before the next.
        let mut previous = start;
        for step in ["build", "copy", "boot"] {
            let started = position(&run, &format!("started:{host}:{step}"));
            let finished = position(&run, &format!("finished:{host}:{step}"));
            assert!(
                previous < started && started < finished && finished < end,
                "{:?}",
                run.events
            );
            previous = finished;
        }
    }
    assert_done_with_final_results(&run, &["web1", "web2"]);
}

#[tokio::test]
async fn phases_run_in_order() {
    let run = DeployHarness {
        config: create_deploy_config(DeployStrategy::Switch, 2),
        ..DeployHarness::new()
    }
    .run(vec![
        make_host_metadata("db1", Some("database"), RebootPolicy::Never),
        make_host_metadata("web1", Some("web"), RebootPolicy::Never),
    ])
    .await;
    assert_eq!(run.results.success_count(), 2);
    let db_start = position(&run, "phase_start:database:1");
    let db_end = position(&run, "phase_complete:database:ok");
    let web_start = position(&run, "phase_start:web:1");
    assert!(db_start < db_end && db_end < web_start);
}

#[tokio::test]
async fn build_and_copy_failures_prevent_activation() {
    for step in [PipelineStep::Build, PipelineStep::Copy] {
        let mut harness = DeployHarness::new();
        harness.config = create_deploy_config(DeployStrategy::Switch, 1);
        if step == PipelineStep::Build {
            harness.nix_backend = MockNixBackend::new().with_build_failures(vec!["web".into()]);
        } else {
            harness.deployer =
                MockDeployBackend::new().with_copy_failures(vec!["web.example.com".into()]);
        }
        let run = harness
            .run(vec![make_host_metadata("web", None, RebootPolicy::Never)])
            .await;
        assert!(!run.results.all_succeeded());
        assert_eq!(run.results.failure_count(), 1);
        assert_eq!(run.host("web").failed_at_step, Some(step));
        assert!(run.has_event("phase_start:default:1"));
        assert!(run.has_event("phase_complete:default:failed"));
        assert!(run.has_event("started:web:build"));
        assert!(run.has_event_starting_with(&format!("failed:web:{step}:")));
        assert_eq!(
            run.has_event("finished:web:build"),
            step == PipelineStep::Copy
        );
        assert_eq!(
            run.has_event("started:web:copy"),
            step == PipelineStep::Copy
        );
        assert!(harness
            .deployer
            .activations_for("web.example.com")
            .is_empty());
        assert!(!run.has_event("started:web:reboot"));
        assert_done_with_final_results(&run, &["web"]);
    }
}

#[tokio::test]
async fn a_failed_build_does_not_block_another_host_in_the_phase() {
    let harness = DeployHarness {
        config: create_deploy_config(DeployStrategy::Switch, 2),
        nix_backend: MockNixBackend::new().with_build_failures(vec!["host2".into()]),
        ..DeployHarness::new()
    };
    let run = harness
        .run(vec![
            make_host_metadata("host1", Some("p1"), RebootPolicy::Never),
            make_host_metadata("host2", Some("p1"), RebootPolicy::Never),
        ])
        .await;
    assert!(!run.results.all_succeeded());
    assert_eq!(run.results.failure_count(), 1);
    assert_eq!(run.results.success_count(), 1);
    assert!(run.has_event("finished:host1:build"));
    assert!(run.has_event("finished:host1:copy"));
    assert!(run.has_event("finished:host1:boot"));
    assert!(run.has_event_starting_with("failed:host2:build:"));
    assert!(!run.has_event("started:host2:copy"));
    assert_eq!(harness.deployer.copy_count("host2.example.com"), 0);
}

#[tokio::test]
async fn test_deploy_ignore_phases_flag() {
    let hosts = vec![
        make_host_metadata("db1", Some("database"), RebootPolicy::Never),
        make_host_metadata("web1", Some("web"), RebootPolicy::Never),
    ];

    let config = DeployConfiguration {
        ignore_phases: true,
        ..create_deploy_config(DeployStrategy::Switch, 2)
    };

    let run = DeployHarness {
        config,
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert_eq!(run.results.success_count(), 2);

    let events = run.events;

    // Both hosts should be in "_all" phase (parallel-per-host model)
    assert!(events.contains(&"phase_start:_all:2".to_string()));

    // Should NOT have separate database/web phases
    assert!(!events.iter().any(|e| e.contains(":database:")));
    assert!(!events.iter().any(|e| e.contains(":web:")));
}

#[tokio::test]
async fn test_deploy_phase_failure_stops_next_phase() {
    // Phase 1 activation fails, Phase 2 should never start

    let deployer = MockDeployBackend::new()
        .with_activate_failures(vec!["phase1-host.example.com".to_string()]);

    let hosts = vec![
        make_host_metadata("phase1-host", Some("phase1"), RebootPolicy::Never),
        make_host_metadata("phase2-host", Some("phase2"), RebootPolicy::Never),
    ];

    let config = create_deploy_config(DeployStrategy::Switch, 1);

    let run = DeployHarness {
        config,
        deployer,
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    // Deploy should succeed but with failures and skipped phases

    assert!(!run.results.all_succeeded(), "Deploy should have failures");
    assert_eq!(run.results.failure_count(), 1);
    assert_eq!(
        run.results.skipped_phases.len(),
        1,
        "Phase2 should be skipped"
    );

    let events = run.events;

    // Phase1 should have all events (build, copy, deploy)
    assert!(events.iter().any(|e| e.contains("phase1")));
    assert!(events.iter().any(|e| e.contains("phase1-host")));

    // Phase2 should have NO events (build, copy, or activate)
    assert!(
        !events.iter().any(|e| e.contains("phase2")),
        "Phase2 should not start after phase1 failure"
    );
    assert!(
        !events.iter().any(|e| e.contains("phase2-host")),
        "Phase2 host should not be processed"
    );
}

fn kernel_change(host: &str) -> MockRebootBackend {
    MockRebootBackend::new().with_reboot_required(HashMap::from([(
        format!("{host}.example.com"),
        RebootReason::KernelChanged {
            old: "/nix/store/old-kernel".into(),
            new: "/nix/store/new-kernel".into(),
        },
    )]))
}

#[tokio::test]
async fn automatic_deploy_respects_reboot_policy_detection_and_skip_reboot() {
    use RebootPolicy::{Always, Auto, Never};
    // Policy, kernel changed, reboot allowed, expected activation, expected reboot.
    for (policy, changed, allowed, mode, reboot) in [
        (Auto, false, true, ActivationMode::Switch, false),
        (Auto, true, true, ActivationMode::Boot, true),
        (Auto, true, false, ActivationMode::Boot, false),
        (Always, false, true, ActivationMode::Boot, true),
        (Always, false, false, ActivationMode::Boot, false),
        (Never, true, true, ActivationMode::Boot, false),
    ] {
        let mut harness = DeployHarness::new();
        harness.config.allow_reboot = allowed;
        if changed {
            harness.reboot_backend = kernel_change("web");
        }
        let run = harness
            .run(vec![make_host_metadata("web", None, policy.clone())])
            .await;
        let host = run.host("web");
        assert!(
            host.success,
            "{policy:?}, changed={changed}, allowed={allowed}: {host:?}"
        );
        assert_eq!(host.activation_mode, Some(mode));
        assert_eq!(host.rebooted, reboot);
        let activated = position(&run, &format!("finished:web:{}", mode.label()));
        assert_eq!(run.has_event("started:web:reboot"), reboot);
        assert_eq!(run.has_event("finished:web:reboot"), reboot);
        if reboot {
            let started = position(&run, "started:web:reboot");
            assert!(activated < started && started < position(&run, "finished:web:reboot"));
        }
    }
}

#[tokio::test]
async fn failed_reboot_reports_the_error_after_activation() {
    let reboot_backend = MockRebootBackend::new()
        .with_reboot_required(HashMap::from([(
            "web.example.com".into(),
            RebootReason::InitrdChanged {
                old: "/nix/store/old-initrd".into(),
                new: "/nix/store/new-initrd".into(),
            },
        )]))
        .with_reboot_failures(vec!["web.example.com".into()]);
    let run = DeployHarness {
        reboot_backend,
        ..DeployHarness::new()
    }
    .run(vec![make_host_metadata("web", None, RebootPolicy::Auto)])
    .await;
    assert!(!run.results.all_succeeded());
    assert_eq!(run.results.failure_count(), 1);
    let host = run.host("web");
    assert!(!host.success);
    assert_eq!(host.failed_at_step, Some(PipelineStep::Reboot));
    assert!(host
        .error_message
        .as_deref()
        .unwrap()
        .contains("reboot failed"));
    assert!(position(&run, "finished:web:boot") < position(&run, "started:web:reboot"));
    assert!(run.has_event_starting_with("failed:web:reboot:"));
    assert!(!run.has_event("finished:web:reboot"));
}

#[tokio::test]
async fn boot_mode_stages_the_system_without_rebooting_under_any_policy() {
    for policy in [
        RebootPolicy::Auto,
        RebootPolicy::Never,
        RebootPolicy::Always,
    ] {
        let harness = DeployHarness {
            reboot_backend: kernel_change("bravo"),
            config: create_deploy_config(DeployStrategy::Boot, 1),
            ..DeployHarness::new()
        };
        let run = harness
            .run(vec![make_host_metadata("bravo", None, policy.clone())])
            .await;
        let bravo = run.host("bravo");
        assert!(bravo.success, "{policy:?}: {bravo:?}");
        assert_eq!(bravo.activation_mode, Some(ActivationMode::Boot));
        assert!(!bravo.rebooted, "{policy:?} rebooted");
        assert!(!run.has_event("started:bravo:reboot"));
    }
}

#[tokio::test]
async fn test_deploy_never_reboots_darwin_hosts() {
    let reboot_backend = MockRebootBackend::new().with_reboot_required(
        [(
            "falcon.example.com".to_string(),
            RebootReason::CriticalService("audit.service".to_string()),
        )]
        .into_iter()
        .collect(),
    );

    for strategy in [DeployStrategy::Auto, DeployStrategy::Switch] {
        let mut falcon = make_host_metadata("falcon", Some("default"), RebootPolicy::Always);
        falcon.system_type = SystemType::Darwin;

        let config = create_deploy_config(strategy, 1);

        let run = DeployHarness {
            config,
            reboot_backend: reboot_backend.clone(),
            ..DeployHarness::new()
        }
        .run(vec![falcon])
        .await;

        assert!(run.host("falcon").success);
        assert!(!run.host("falcon").rebooted);
        let events = run.events;
        assert!(
            !events.iter().any(|e| e == "started:falcon:reboot"),
            "{:?} deployment rebooted a Darwin host. Events: {:?}",
            strategy,
            events
        );
    }
}

#[tokio::test]
async fn test_each_host_activates_as_its_own_system_type() {
    let harness = DeployHarness::new();
    let mut falcon = make_host_metadata("falcon", Some("p1"), RebootPolicy::Auto);
    falcon.system_type = SystemType::Darwin;

    let run = harness
        .run(vec![
            falcon,
            make_host_metadata("bravo", Some("p1"), RebootPolicy::Never),
        ])
        .await;

    assert_eq!(run.results.success_count(), 2);
    assert_eq!(
        harness.deployer.activations_for("falcon.example.com"),
        [(ActivationMode::Switch, SystemType::Darwin)]
    );
    assert_eq!(
        harness.deployer.activations_for("bravo.example.com"),
        [(ActivationMode::Boot, SystemType::NixOS)]
    );
}

#[tokio::test]
async fn test_host_without_a_hostname_fails_alone() {
    let harness = DeployHarness::new();
    let mut falcon = make_host_metadata("falcon", Some("p1"), RebootPolicy::Auto);
    falcon.system_type = SystemType::Darwin;
    falcon.fqdn = None;

    let run = harness
        .run(vec![
            falcon,
            make_host_metadata("bravo", Some("p1"), RebootPolicy::Never),
        ])
        .await;

    let falcon = run.host("falcon");
    assert_eq!(falcon.failed_at_step, Some(PipelineStep::Build));
    assert!(
        falcon
            .error_message
            .as_deref()
            .is_some_and(|reason| reason.contains("Host 'falcon' has no networking.hostName")),
        "{falcon:?}"
    );
    assert!(run.host("bravo").success);
    assert_eq!(harness.deployer.copy_count("bravo.example.com"), 1);
}

#[tokio::test]
async fn test_each_host_gets_its_closure_copied_once() {
    let harness = DeployHarness::new();

    let run = harness
        .run(vec![
            make_host_metadata("bravo", Some("p1"), RebootPolicy::Never),
            make_host_metadata("raven", Some("p1"), RebootPolicy::Never),
        ])
        .await;

    assert_eq!(run.results.success_count(), 2);
    assert_eq!(harness.deployer.copy_count("bravo.example.com"), 1);
    assert_eq!(harness.deployer.copy_count("raven.example.com"), 1);
}

#[tokio::test]
async fn each_host_activates_once_in_the_requested_mode() {
    for (strategy, mode) in [
        (DeployStrategy::Switch, ActivationMode::Switch),
        (DeployStrategy::Boot, ActivationMode::Boot),
        (DeployStrategy::Test, ActivationMode::Test),
        (DeployStrategy::DryRun, ActivationMode::DryActivate),
    ] {
        let harness = DeployHarness {
            config: create_deploy_config(strategy, 3),
            ..DeployHarness::new()
        };
        let names = ["atlas", "bravo", "cactus"];
        let hosts = names
            .iter()
            .map(|name| make_host_metadata(name, None, RebootPolicy::Auto))
            .collect();
        let run = harness.run(hosts).await;
        assert!(run.results.all_succeeded());
        assert_eq!(run.results.success_count(), names.len());
        for name in names {
            assert_eq!(
                run.host(name).activation_mode,
                Some(mode),
                "{strategy:?} on {name}"
            );
            assert_eq!(
                harness
                    .deployer
                    .activations_for(&format!("{name}.example.com")),
                [(mode, SystemType::NixOS)],
                "{strategy:?} on {name}"
            );
        }
    }
}
