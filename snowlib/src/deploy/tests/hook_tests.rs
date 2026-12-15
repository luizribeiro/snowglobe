//! Hook integration tests

use super::*;
use crate::backends::hook::MockHookBackend;
use crate::hooks::{HookConfig, HookLocation, HookStage};

#[tokio::test]
async fn test_deploy_with_pre_deploy_hooks() {
    let hosts = vec![HostMetadata {
        hooks: vec![
            HookConfig::test_fixture(
                "test-hook",
                HookStage::PreDeploy,
                HookLocation::Local,
                "kubectl drain ${SNOW_HOSTNAME} --timeout=300s",
            ),
            HookConfig::test_fixture(
                "test-hook",
                HookStage::PreDeploy,
                HookLocation::Remote,
                "systemctl stop important-service",
            ),
        ],
        ..make_host_metadata("test-host", Some("production"), RebootPolicy::Auto)
    }];

    let config = create_deploy_config(DeployStrategy::Switch, 1);

    let run = DeployHarness {
        config,
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert!(run.results.all_succeeded());

    let executed_hooks = run.executed_hooks;
    assert_eq!(executed_hooks.len(), 2);
    assert_eq!(executed_hooks[0].1, HookStage::PreDeploy);
    assert_eq!(executed_hooks[0].2, HookLocation::Local);
    assert!(executed_hooks[0].3.contains("kubectl drain"));
    assert_eq!(executed_hooks[1].1, HookStage::PreDeploy);
    assert_eq!(executed_hooks[1].2, HookLocation::Remote);
    assert!(executed_hooks[1].3.contains("systemctl stop"));
}

#[tokio::test]
async fn test_deploy_with_post_deploy_hooks() {
    let hosts = vec![HostMetadata {
        hooks: vec![HookConfig::test_fixture(
            "test-hook",
            HookStage::PostDeploy,
            HookLocation::Remote,
            "systemctl start important-service",
        )],
        ..make_host_metadata("test-host", Some("production"), RebootPolicy::Auto)
    }];

    let config = create_deploy_config(DeployStrategy::Switch, 1);

    let run = DeployHarness {
        config,
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert!(run.results.all_succeeded());

    let executed_hooks = run.executed_hooks;
    assert_eq!(executed_hooks.len(), 1);
    assert_eq!(executed_hooks[0].1, HookStage::PostDeploy);
    assert_eq!(executed_hooks[0].2, HookLocation::Remote);
    assert!(executed_hooks[0].3.contains("systemctl start"));
}

#[tokio::test]
async fn test_deploy_with_post_reboot_hooks() {
    let hosts = vec![HostMetadata {
        hooks: vec![HookConfig::test_fixture(
            "test-hook",
            HookStage::PostReboot,
            HookLocation::Local,
            "kubectl uncordon ${SNOW_HOSTNAME}",
        )],
        ..make_host_metadata("test-host", Some("production"), RebootPolicy::Always)
    }];

    let config = create_deploy_config(DeployStrategy::Switch, 1);

    let run = DeployHarness {
        config,
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert!(run.results.all_succeeded());

    let phase_result = &run.results.phases[0];
    assert!(
        phase_result.hosts[0].rebooted,
        "Host should have rebooted due to reboot_policy=Always"
    );

    let executed_hooks = run.executed_hooks;
    assert_eq!(executed_hooks.len(), 1);
    assert_eq!(executed_hooks[0].1, HookStage::PostReboot);
    assert_eq!(executed_hooks[0].2, HookLocation::Local);
    assert!(executed_hooks[0].3.contains("kubectl uncordon"));
}

#[tokio::test]
async fn test_deploy_post_reboot_hooks_not_executed_when_reboot_fails() {
    use crate::backends::reboot::MockRebootBackend;

    let reboot_backend =
        MockRebootBackend::new().with_reboot_failures(vec!["test-host".to_string()]);

    let hosts = vec![HostMetadata {
        hooks: vec![HookConfig::test_fixture(
            "test-hook",
            HookStage::PostReboot,
            HookLocation::Local,
            "kubectl uncordon ${SNOW_HOSTNAME}",
        )],
        ..make_host_metadata("test-host", Some("production"), RebootPolicy::Always)
    }];

    let config = create_deploy_config(DeployStrategy::Switch, 1);

    let run = DeployHarness {
        config,
        reboot_backend,
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert!(
        !run.results.all_succeeded(),
        "Deploy should fail when reboot fails"
    );

    let phase_result = &run.results.phases[0];
    assert!(
        !phase_result.hosts[0].rebooted,
        "Host should not be marked as rebooted when reboot fails"
    );
    assert!(
        !phase_result.hosts[0].success,
        "Host deployment should fail when reboot fails"
    );

    let executed_hooks = run.executed_hooks;
    assert_eq!(
        executed_hooks.len(),
        0,
        "Post-reboot hooks should not execute when reboot fails"
    );
}

#[tokio::test]
async fn test_deploy_pre_deploy_hook_failure_aborts_deployment() {
    let hook_backend = MockHookBackend::new().with_local_failures(vec!["kubectl".to_string()]);

    let hosts = vec![HostMetadata {
        hooks: vec![HookConfig::test_fixture(
            "test-hook",
            HookStage::PreDeploy,
            HookLocation::Local,
            "kubectl drain ${SNOW_HOSTNAME}",
        )],
        ..make_host_metadata("test-host", Some("production"), RebootPolicy::Auto)
    }];

    let config = create_deploy_config(DeployStrategy::Switch, 1);

    let run = DeployHarness {
        config,
        hook_backend: Arc::new(hook_backend),
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert!(!run.results.all_succeeded());
    assert_eq!(run.results.failure_count(), 1);

    let phase_result = &run.results.phases[0];
    assert_eq!(
        phase_result.hosts[0].failed_at_step,
        Some(PipelineStep::PreDeploy),
        "Pre-deploy hook failure should be reported at its own step"
    );

    let executed_hooks = run.executed_hooks;
    assert_eq!(executed_hooks.len(), 1);
}

#[tokio::test]
async fn test_deploy_hook_failure_with_continue_on_failure() {
    let hook_backend = MockHookBackend::new().with_local_failures(vec!["kubectl".to_string()]);

    let mut hook = HookConfig::test_fixture(
        "test-hook",
        HookStage::PreDeploy,
        HookLocation::Local,
        "kubectl drain ${SNOW_HOSTNAME}",
    );
    hook.continue_on_failure = true;

    let hosts = vec![HostMetadata {
        hooks: vec![hook],
        ..make_host_metadata("test-host", Some("production"), RebootPolicy::Auto)
    }];

    let config = create_deploy_config(DeployStrategy::Switch, 1);

    let run = DeployHarness {
        config,
        hook_backend: Arc::new(hook_backend),
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert!(run.results.all_succeeded());

    assert!(run.has_event("hook_complete:test-host:pre-deploy:test-hook:fail"));
    assert!(run.has_event("hooks_complete:test-host:pre-deploy:fail"));
    let executed_hooks = run.executed_hooks;
    assert_eq!(executed_hooks.len(), 1);
}

#[tokio::test]
async fn test_deploy_on_failure_hooks_execute_when_build_fails() {
    let nix_backend = MockNixBackend::new().with_build_failures(vec!["test-host".to_string()]);

    let hosts = vec![HostMetadata {
        hooks: vec![
            HookConfig::test_fixture(
                "test-hook",
                HookStage::PreDeploy,
                HookLocation::Local,
                "pre-deploy hook",
            ),
            HookConfig::test_fixture(
                "test-hook",
                HookStage::OnFailure,
                HookLocation::Local,
                "cleanup on failure",
            ),
        ],
        ..make_host_metadata("test-host", Some("production"), RebootPolicy::Auto)
    }];

    let config = create_deploy_config(DeployStrategy::Switch, 1);

    let run = DeployHarness {
        config,
        nix_backend,
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert!(!run.results.all_succeeded());
    assert_eq!(run.results.failure_count(), 1);

    let executed_hooks = run.executed_hooks;
    assert!(
        executed_hooks.iter().any(|h| h.1 == HookStage::OnFailure),
        "OnFailure hook should execute when build fails"
    );
    assert!(
        !executed_hooks.iter().any(|h| h.1 == HookStage::PreDeploy),
        "PreDeploy hook should not execute when build fails"
    );
}

#[tokio::test]
async fn test_deploy_on_failure_hooks_execute_when_copy_fails() {
    let deployer =
        MockDeployBackend::new().with_copy_failures(vec!["test-host.example.com".to_string()]);

    let hosts = vec![HostMetadata {
        hooks: vec![HookConfig::test_fixture(
            "test-hook",
            HookStage::OnFailure,
            HookLocation::Local,
            "rollback on failure",
        )],
        ..make_host_metadata("test-host", Some("production"), RebootPolicy::Auto)
    }];

    let config = create_deploy_config(DeployStrategy::Switch, 1);

    let run = DeployHarness {
        config,
        deployer,
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert!(!run.results.all_succeeded());

    let executed_hooks = run.executed_hooks;
    assert_eq!(executed_hooks.len(), 1);
    assert_eq!(executed_hooks[0].1, HookStage::OnFailure);
}

#[tokio::test]
async fn test_deploy_hooks_execute_in_parallel_for_multiple_hosts() {
    let hosts = vec![
        HostMetadata {
            hooks: vec![HookConfig::test_fixture(
                "test-hook",
                HookStage::PreDeploy,
                HookLocation::Local,
                "hook for host1",
            )],
            ..make_host_metadata("host1", Some("production"), RebootPolicy::Auto)
        },
        HostMetadata {
            hooks: vec![HookConfig::test_fixture(
                "test-hook",
                HookStage::PreDeploy,
                HookLocation::Local,
                "hook for host2",
            )],
            ..make_host_metadata("host2", Some("production"), RebootPolicy::Auto)
        },
    ];

    let config = create_deploy_config(DeployStrategy::Switch, 2);

    let run = DeployHarness {
        config,
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert!(run.results.all_succeeded());

    let executed_hooks = run.executed_hooks;
    assert_eq!(executed_hooks.len(), 2);
    assert!(executed_hooks.iter().any(|h| h.0 == "host1"));
    assert!(executed_hooks.iter().any(|h| h.0 == "host2"));
}

#[tokio::test]
async fn test_deploy_hook_failure_in_one_host_doesnt_affect_others() {
    let hook_backend =
        MockHookBackend::new().with_remote_failures(vec!["host1.example.com".to_string()]);

    let hosts = vec![
        HostMetadata {
            hooks: vec![HookConfig::test_fixture(
                "test-hook",
                HookStage::PreDeploy,
                HookLocation::Remote,
                "will fail",
            )],
            ..make_host_metadata("host1", Some("production"), RebootPolicy::Auto)
        },
        HostMetadata {
            hooks: vec![HookConfig::test_fixture(
                "test-hook",
                HookStage::PreDeploy,
                HookLocation::Remote,
                "will succeed",
            )],
            ..make_host_metadata("host2", Some("production"), RebootPolicy::Auto)
        },
    ];

    let config = create_deploy_config(DeployStrategy::Switch, 2);

    let run = DeployHarness {
        config,
        hook_backend: Arc::new(hook_backend),
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert_eq!(run.results.success_count(), 1);
    assert_eq!(run.results.failure_count(), 1);

    let phase_result = &run.results.phases[0];
    let host1_result = phase_result
        .hosts
        .iter()
        .find(|h| h.hostname == "host1")
        .unwrap();
    let host2_result = phase_result
        .hosts
        .iter()
        .find(|h| h.hostname == "host2")
        .unwrap();

    assert!(!host1_result.success);
    assert!(host2_result.success);
}

#[tokio::test]
async fn test_full_pipeline_all_hook_stages_execute_in_order() {
    let hosts = vec![HostMetadata {
        name: "k8s-node-01".to_string(),
        fqdn: Some("k8s-node-01.cluster.local".to_string()),
        phase: Some("production".to_string()),
        tags: vec![],
        reboot_policy: RebootPolicy::Always,
        system_type: SystemType::NixOS,
        system: None,
        serial_group: None,
        ssh_port: None,
        optional: false,
        ignored_failed_units: Vec::new(),
        hooks: vec![
            HookConfig::test_fixture(
                "drain-node",
                HookStage::PreDeploy,
                HookLocation::Local,
                "kubectl drain k8s-node-01 --ignore-daemonsets --timeout=5m",
            ),
            HookConfig::test_fixture(
                "stop-services",
                HookStage::PreDeploy,
                HookLocation::Remote,
                "systemctl stop kubelet containerd",
            ),
            HookConfig::test_fixture(
                "health-check",
                HookStage::PostDeploy,
                HookLocation::Remote,
                "systemctl is-active kubelet containerd",
            ),
            HookConfig::test_fixture(
                "uncordon-node",
                HookStage::PostReboot,
                HookLocation::Local,
                "kubectl uncordon k8s-node-01",
            ),
            HookConfig::test_fixture(
                "slack-notify",
                HookStage::PostReboot,
                HookLocation::Local,
                "curl -X POST https://hooks.slack.com/services/XXX -d '{\"text\":\"Deploy complete\"}'",
            ),
        ],
    }];

    let config = create_deploy_config(DeployStrategy::Switch, 1);

    let run = DeployHarness {
        config,
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert!(run.results.all_succeeded());

    let phase_result = &run.results.phases[0];
    assert!(
        phase_result.hosts[0].rebooted,
        "Host should have rebooted due to reboot_policy=Always"
    );

    let executed_hooks = run.executed_hooks;
    assert_eq!(executed_hooks.len(), 5, "All 5 hooks should have executed");

    // Verify hooks executed in correct order
    // Within each stage, hooks execute alphabetically by name
    assert_eq!(executed_hooks[0].1, HookStage::PreDeploy);
    assert!(executed_hooks[0].3.contains("kubectl drain"));

    assert_eq!(executed_hooks[1].1, HookStage::PreDeploy);
    assert!(executed_hooks[1].3.contains("systemctl stop"));

    // PostReboot hooks execute alphabetically: "slack-notify" < "uncordon-node"
    assert_eq!(executed_hooks[2].1, HookStage::PostReboot);
    assert!(executed_hooks[2].3.contains("curl"));

    assert_eq!(executed_hooks[3].1, HookStage::PostReboot);
    assert!(executed_hooks[3].3.contains("kubectl uncordon"));

    assert_eq!(executed_hooks[4].1, HookStage::PostDeploy);
    assert!(executed_hooks[4].3.contains("systemctl is-active"));
}

#[tokio::test]
async fn test_pipeline_environment_variables_propagated_correctly() {
    use crate::backends::hook::SystemHookBackend;
    let real_hook_backend = SystemHookBackend::new(None, crate::process::OutputMode::Capture);
    let mut check_env = HookConfig::test_fixture(
        "check-env-vars",
        HookStage::PreDeploy,
        HookLocation::Local,
        r#"test "$SNOW_HOSTNAME" = "web-server-01" && test "$SNOW_PHASE" = "staging" && test "$CUSTOM_VAR" = "custom_value""#,
    );
    check_env
        .environment
        .insert("CUSTOM_VAR".to_owned(), "custom_value".to_owned());
    let hosts = vec![HostMetadata {
        hooks: vec![
            check_env,
            HookConfig::test_fixture(
                "check-store-path",
                HookStage::PostDeploy,
                HookLocation::Local,
                r#"test "$SNOW_STORE_PATH" = "/nix/store/mock-web-server-01""#,
            ),
        ],
        ..make_host_metadata("web-server-01", Some("staging"), RebootPolicy::Always)
    }];

    let config = create_deploy_config(DeployStrategy::Switch, 1);

    let run = DeployHarness {
        config,
        real_hook_backend: Some(Arc::new(real_hook_backend)),
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert!(
        run.results.all_succeeded(),
        "All environment variables should be set correctly in hooks"
    );
}

#[tokio::test]
async fn test_pipeline_hooks_execute_by_priority_order() {
    let mut hook1 = HookConfig::test_fixture(
        "third-priority",
        HookStage::PreDeploy,
        HookLocation::Local,
        "echo third",
    );
    hook1.priority = 30;

    let mut hook2 = HookConfig::test_fixture(
        "first-priority",
        HookStage::PreDeploy,
        HookLocation::Local,
        "echo first",
    );
    hook2.priority = 10;

    let mut hook3 = HookConfig::test_fixture(
        "second-priority",
        HookStage::PreDeploy,
        HookLocation::Local,
        "echo second",
    );
    hook3.priority = 20;

    let hosts = vec![HostMetadata {
        name: "priority-test".to_string(),
        fqdn: Some("priority-test.local".to_string()),
        phase: Some("test".to_string()),
        tags: vec![],
        reboot_policy: RebootPolicy::Never,
        system_type: SystemType::NixOS,
        system: None,
        serial_group: None,
        ssh_port: None,
        optional: false,
        ignored_failed_units: Vec::new(),
        hooks: vec![hook1, hook2, hook3],
    }];

    let config = DeployConfiguration {
        allow_reboot: false,
        ..create_deploy_config(DeployStrategy::Switch, 1)
    };

    let run = DeployHarness {
        config,
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert!(run.results.all_succeeded());

    let executed_hooks = run.executed_hooks;
    assert_eq!(executed_hooks.len(), 3);

    // Verify execution order matches priority (lower priority number = executes first)
    assert!(
        executed_hooks[0].3.contains("first"),
        "Hook with priority=10 should execute first"
    );
    assert!(
        executed_hooks[1].3.contains("second"),
        "Hook with priority=20 should execute second"
    );
    assert!(
        executed_hooks[2].3.contains("third"),
        "Hook with priority=30 should execute third"
    );
}

#[tokio::test]
async fn test_post_reboot_hooks_not_executed_when_no_reboot_needed() {
    let hosts = vec![HostMetadata {
        name: "no-reboot-host".to_string(),
        fqdn: Some("no-reboot-host.local".to_string()),
        phase: Some("test".to_string()),
        tags: vec![],
        reboot_policy: RebootPolicy::Never,
        system_type: SystemType::NixOS,
        system: None,
        serial_group: None,
        ssh_port: None,
        optional: false,
        ignored_failed_units: Vec::new(),
        hooks: vec![
            HookConfig::test_fixture(
                "pre-deploy-hook",
                HookStage::PreDeploy,
                HookLocation::Local,
                "echo pre-deploy",
            ),
            HookConfig::test_fixture(
                "post-deploy-hook",
                HookStage::PostDeploy,
                HookLocation::Local,
                "echo post-deploy",
            ),
            HookConfig::test_fixture(
                "post-reboot-hook",
                HookStage::PostReboot,
                HookLocation::Local,
                "kubectl uncordon no-reboot-host",
            ),
        ],
    }];

    let config = DeployConfiguration {
        allow_reboot: false,
        ..create_deploy_config(DeployStrategy::Switch, 1)
    };

    let run = DeployHarness {
        config,
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert!(run.results.all_succeeded());

    let phase_result = &run.results.phases[0];
    assert!(
        !phase_result.hosts[0].rebooted,
        "Host should not have rebooted with reboot_policy=Never"
    );

    let executed_hooks = run.executed_hooks;
    assert_eq!(
        executed_hooks.len(),
        2,
        "Only pre-deploy and post-deploy hooks should execute"
    );

    assert_eq!(executed_hooks[0].1, HookStage::PreDeploy);
    assert_eq!(executed_hooks[1].1, HookStage::PostDeploy);

    // Verify post-reboot hook did NOT execute
    assert!(
        !executed_hooks.iter().any(|h| h.1 == HookStage::PostReboot),
        "Post-reboot hooks should not execute when host doesn't reboot"
    );
}

#[tokio::test]
async fn test_hook_observer_callbacks_invoked_correctly() {
    let hosts = vec![HostMetadata {
        name: "observer-test".to_string(),
        fqdn: Some("observer-test.local".to_string()),
        phase: Some("test".to_string()),
        tags: vec![],
        reboot_policy: RebootPolicy::Never,
        system_type: SystemType::NixOS,
        system: None,
        serial_group: None,
        ssh_port: None,
        optional: false,
        ignored_failed_units: Vec::new(),
        hooks: vec![
            HookConfig::test_fixture(
                "first-hook",
                HookStage::PreDeploy,
                HookLocation::Local,
                "echo first",
            ),
            HookConfig::test_fixture(
                "second-hook",
                HookStage::PreDeploy,
                HookLocation::Local,
                "echo second",
            ),
            HookConfig::test_fixture(
                "post-hook",
                HookStage::PostDeploy,
                HookLocation::Local,
                "echo post",
            ),
        ],
    }];

    let config = DeployConfiguration {
        allow_reboot: false,
        ..create_deploy_config(DeployStrategy::Switch, 1)
    };

    let run = DeployHarness {
        config,
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert!(run.results.all_succeeded());

    let events = run.events;

    // Verify hooks_start called for PreDeploy stage
    assert!(
        events
            .iter()
            .any(|e| e == "hooks_start:observer-test:pre-deploy"),
        "hooks_start should be called for the pre-deploy stage. Events: {:?}",
        events
    );

    // Verify individual hook_start/hook_complete called for each hook
    assert!(
        events
            .iter()
            .any(|e| e == "hook_start:observer-test:pre-deploy:first-hook"),
        "hook_start should be called for first-hook. Events: {:?}",
        events
    );
    assert!(
        events
            .iter()
            .any(|e| e == "hook_complete:observer-test:pre-deploy:first-hook:ok"),
        "hook_complete should be called for first-hook. Events: {:?}",
        events
    );
    assert!(
        events
            .iter()
            .any(|e| e == "hook_start:observer-test:pre-deploy:second-hook"),
        "hook_start should be called for second-hook. Events: {:?}",
        events
    );
    assert!(
        events
            .iter()
            .any(|e| e == "hook_complete:observer-test:pre-deploy:second-hook:ok"),
        "hook_complete should be called for second-hook. Events: {:?}",
        events
    );

    // Verify hooks_complete called for PreDeploy stage
    assert!(
        events
            .iter()
            .any(|e| e == "hooks_complete:observer-test:pre-deploy:ok"),
        "hooks_complete should be called for the pre-deploy stage. Events: {:?}",
        events
    );

    // Verify PostDeploy hooks also trigger observer callbacks
    assert!(
        events
            .iter()
            .any(|e| e == "hooks_start:observer-test:post-deploy"),
        "hooks_start should be called for the post-deploy stage. Events: {:?}",
        events
    );
    assert!(
        events
            .iter()
            .any(|e| e == "hook_start:observer-test:post-deploy:post-hook"),
        "hook_start should be called for post-hook. Events: {:?}",
        events
    );
    assert!(
        events
            .iter()
            .any(|e| e == "hooks_complete:observer-test:post-deploy:ok"),
        "hooks_complete should be called for the post-deploy stage. Events: {:?}",
        events
    );
}

#[tokio::test]
async fn test_hook_observer_callbacks_on_failure() {
    let hook_backend = MockHookBackend::new().with_local_failures(vec!["fail".to_string()]);

    let hosts = vec![HostMetadata {
        name: "fail-test".to_string(),
        fqdn: Some("fail-test.local".to_string()),
        phase: Some("test".to_string()),
        tags: vec![],
        reboot_policy: RebootPolicy::Never,
        system_type: SystemType::NixOS,
        system: None,
        serial_group: None,
        ssh_port: None,
        optional: false,
        ignored_failed_units: Vec::new(),
        hooks: vec![HookConfig::test_fixture(
            "failing-hook",
            HookStage::PreDeploy,
            HookLocation::Local,
            "fail command",
        )],
    }];

    let config = DeployConfiguration {
        allow_reboot: false,
        ..create_deploy_config(DeployStrategy::Switch, 1)
    };

    let run = DeployHarness {
        config,
        hook_backend: Arc::new(hook_backend),
        ..DeployHarness::new()
    }
    .run(hosts)
    .await;

    assert!(!run.results.all_succeeded());

    let events = run.events;

    // Verify hook_start was called
    assert!(
        events
            .iter()
            .any(|e| e == "hook_start:fail-test:pre-deploy:failing-hook"),
        "hook_start should be called even for failing hooks. Events: {:?}",
        events
    );

    // Verify hook_complete called with failure status
    assert!(
        events
            .iter()
            .any(|e| e == "hook_complete:fail-test:pre-deploy:failing-hook:fail"),
        "hook_complete should be called with fail status. Events: {:?}",
        events
    );

    // Verify hooks_complete called with failure status
    assert!(
        events
            .iter()
            .any(|e| e == "hooks_complete:fail-test:pre-deploy:fail"),
        "hooks_complete should be called with fail status. Events: {:?}",
        events
    );
}
