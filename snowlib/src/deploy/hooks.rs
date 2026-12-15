//! Hook execution orchestration for deployment pipeline

use crate::backends::deploy::DeployTarget;
use crate::backends::hook::{HookBackend, HookResult};
use crate::error::{DeployError, Result};
use crate::hooks::{HookConfig, HookLocation, HookStage};
use crate::observer::DeployObserver;
use std::collections::HashMap;
use std::time::Duration;

/// Execute a host's hooks in priority order, stopping at the first mandatory failure.
pub(super) async fn execute_hooks_for_stage(
    backend: &dyn HookBackend,
    hostname: &str,
    hooks: &[HookConfig],
    stage: HookStage,
    target: Option<&DeployTarget>,
    env: &HashMap<String, String>,
    observer: &dyn DeployObserver,
) -> Result<()> {
    let mut stage_hooks: Vec<_> = hooks.iter().filter(|h| h.stage == stage).collect();
    if stage_hooks.is_empty() {
        return Ok(());
    }
    stage_hooks.sort_by_key(|hook| (hook.priority, &hook.name));

    observer.on_hooks_start(hostname, stage);
    let mut all_succeeded = true;

    for hook in stage_hooks {
        let merged_env = hook_environment(hostname, hook, env)?;
        observer.on_hook_start(hostname, stage, &hook.name);
        let result = run_hook(backend, hostname, hook, target, &merged_env).await?;
        observer.on_hook_complete(hostname, stage, &hook.name, result.success);
        if result.success {
            continue;
        }

        all_succeeded = false;
        let failure = hook_failure(hostname, hook, &result, u64::from(hook.retries) + 1);
        if hook.continue_on_failure {
            tracing::warn!(
                "{failure}, continuing as it may fail: {}",
                last_stderr_line(&result.stderr)
            );
            continue;
        }

        tracing::error!("{failure}: {}", result.stderr.trim());
        observer.on_hooks_complete(hostname, stage, false);
        return Err(DeployError::CommandFailed {
            host: hostname.to_string(),
            command: format!("Hook '{}' ({stage}): {}", hook.name, hook.command),
            exit_code: result.exit_code.unwrap_or(-1),
            stderr: result.stderr,
            stdout: result.stdout,
        }
        .into());
    }

    observer.on_hooks_complete(hostname, stage, all_succeeded);
    Ok(())
}

fn hook_environment(
    hostname: &str,
    hook: &HookConfig,
    base: &HashMap<String, String>,
) -> Result<HashMap<String, String>> {
    let mut env = base.clone();
    for path in &hook.environment_files {
        match load_env_file(path) {
            Ok(vars) => env.extend(vars),
            Err(error) => {
                tracing::error!(
                    "Failed to load environment file {path:?} for hook '{}' on {hostname}: {error}",
                    hook.name
                );
                if !hook.continue_on_failure {
                    return Err(error);
                }
            }
        }
    }
    // Explicit settings take precedence over all files.
    env.extend(hook.environment.clone());
    Ok(env)
}

async fn run_hook(
    backend: &dyn HookBackend,
    hostname: &str,
    hook: &HookConfig,
    target: Option<&DeployTarget>,
    env: &HashMap<String, String>,
) -> Result<HookResult> {
    let max_attempts = u64::from(hook.retries) + 1;
    let mut attempt = 1;
    loop {
        tracing::info!(
            "Executing {} hook '{}' for {hostname} (attempt {attempt}/{max_attempts}): {}",
            hook.stage,
            hook.name,
            hook.command
        );
        let result = match hook.location {
            HookLocation::Local => backend.execute_local(hook, env).await?,
            HookLocation::Remote => {
                let target = target.ok_or_else(|| DeployError::Failed {
                    host: hostname.to_string(),
                    source: std::io::Error::other(
                        "Remote hook execution requires target, but target is None",
                    ),
                })?;
                backend.execute_remote(target, hook, env).await?
            }
        };

        if result.success {
            tracing::info!(
                "Hook '{}' completed successfully for {hostname} in {:?}",
                hook.name,
                result.duration
            );
            return Ok(result);
        }
        if attempt == max_attempts {
            return Ok(result);
        }
        tracing::warn!(
            "{}, retrying in {}s: {}",
            hook_failure(hostname, hook, &result, attempt),
            hook.retry_delay,
            last_stderr_line(&result.stderr)
        );
        tokio::time::sleep(Duration::from_secs(hook.retry_delay)).await;
        attempt += 1;
    }
}

fn load_env_file(path: &std::path::Path) -> Result<HashMap<String, String>> {
    let contents =
        std::fs::read_to_string(path).map_err(|source| crate::error::IoError::HookEnvFile {
            path: path.to_path_buf(),
            source,
        })?;

    let mut env_vars = HashMap::new();
    for (line_num, line) in contents.lines().enumerate() {
        let line = line.trim();

        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if let Some((key, value)) = line.split_once('=') {
            env_vars.insert(key.trim().to_string(), value.trim().to_string());
        } else {
            tracing::warn!(
                "Skipping invalid line {} in {:?}: {}",
                line_num + 1,
                path,
                line
            );
        }
    }

    Ok(env_vars)
}

/// As in "raven: hook 'drain' (pre-deploy) failed with exit code 1 after 3 attempts"
fn hook_failure(hostname: &str, hook: &HookConfig, result: &HookResult, attempts: u64) -> String {
    let exit = match result.exit_code {
        Some(code) => format!("with exit code {code}"),
        None => "without an exit code".to_string(),
    };
    let tries = match attempts {
        1 => String::new(),
        _ => format!(" after {attempts} attempts"),
    };
    format!(
        "{hostname}: hook '{}' ({}) failed {exit}{tries}",
        hook.name, hook.stage
    )
}

/// A failed command's last words on stderr usually say why it failed
fn last_stderr_line(stderr: &str) -> &str {
    stderr
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or("no output")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::hook::MockHookBackend;
    use crate::backends::hook::SystemHookBackend;
    use crate::process::OutputMode;

    fn failed_hook(exit_code: Option<i32>) -> HookResult {
        HookResult {
            success: false,
            exit_code,
            stdout: String::new(),
            stderr: "storage on raven is degraded\n".to_string(),
            duration: Duration::from_secs(2),
        }
    }

    fn drain_hook() -> HookConfig {
        HookConfig::test_fixture(
            "drain",
            HookStage::PreDeploy,
            HookLocation::Local,
            "kubectl drain raven",
        )
    }

    #[test]
    fn test_hook_failure_gives_the_stage_and_plain_exit_code() {
        assert_eq!(
            hook_failure("raven", &drain_hook(), &failed_hook(Some(1)), 1),
            "raven: hook 'drain' (pre-deploy) failed with exit code 1"
        );
    }

    #[test]
    fn test_hook_failure_counts_the_attempts() {
        assert_eq!(
            hook_failure("raven", &drain_hook(), &failed_hook(Some(3)), 4),
            "raven: hook 'drain' (pre-deploy) failed with exit code 3 after 4 attempts"
        );
    }

    #[test]
    fn test_hook_failure_of_a_killed_hook() {
        assert_eq!(
            hook_failure("raven", &drain_hook(), &failed_hook(None), 1),
            "raven: hook 'drain' (pre-deploy) failed without an exit code"
        );
    }

    #[test]
    fn test_last_stderr_line_skips_trailing_blank_lines() {
        let stderr = "node/raven cordoned\nerror: cannot evict pod storage-0\n\n  \n";

        assert_eq!(
            last_stderr_line(stderr),
            "error: cannot evict pod storage-0"
        );
    }

    #[test]
    fn test_last_stderr_line_of_a_silent_hook() {
        assert_eq!(last_stderr_line(""), "no output");
        assert_eq!(last_stderr_line("\n \n"), "no output");
    }

    async fn run_stage(
        backend: &dyn HookBackend,
        hooks: &[HookConfig],
        stage: HookStage,
        target: Option<&DeployTarget>,
    ) -> Result<()> {
        execute_hooks_for_stage(
            backend,
            "test-host",
            hooks,
            stage,
            target,
            &HashMap::from([("SNOW_HOSTNAME".to_owned(), "test-host".to_owned())]),
            &crate::observer::NoopObserver,
        )
        .await
    }

    #[tokio::test]
    async fn each_stage_runs_only_its_own_hooks() {
        let backend = MockHookBackend::new();
        let hooks = HookStage::ALL
            .map(|stage| HookConfig::test_fixture("check", stage, HookLocation::Local, "check"));
        run_stage(&backend, &[], HookStage::PreDeploy, None)
            .await
            .unwrap();
        run_stage(&backend, &hooks[1..], HookStage::PreDeploy, None)
            .await
            .unwrap();
        assert!(backend.get_executed_hooks().is_empty());

        for stage in HookStage::ALL {
            run_stage(&backend, &hooks, stage, None).await.unwrap();
        }
        let stages: Vec<_> = backend
            .get_executed_hooks()
            .into_iter()
            .map(|call| call.1)
            .collect();
        assert_eq!(stages, HookStage::ALL);
    }

    #[tokio::test]
    async fn local_and_remote_hooks_run_in_priority_then_name_order() {
        use HookLocation::{Local, Remote};
        let backend = MockHookBackend::new();
        let target = DeployTarget::with_user("deploy", "remote-host");
        let stage = HookStage::PostDeploy;
        let hooks = [
            (100, "beta", Remote),
            (200, "last", Local),
            (100, "alpha", Local),
            (-10, "first", Remote),
            (50, "second", Local),
        ]
        .map(|(priority, name, location)| HookConfig {
            priority,
            ..HookConfig::test_fixture(name, stage, location, name)
        });

        run_stage(&backend, &hooks, stage, Some(&target))
            .await
            .unwrap();
        assert_eq!(
            backend.get_executed_hooks(),
            [
                ("remote-host".into(), stage, Remote, "first".into()),
                ("test-host".into(), stage, Local, "second".into()),
                ("test-host".into(), stage, Local, "alpha".into()),
                ("remote-host".into(), stage, Remote, "beta".into()),
                ("test-host".into(), stage, Local, "last".into()),
            ]
        );
    }

    #[tokio::test]
    async fn remote_hooks_require_a_target_and_report_remote_failure() {
        let backend = MockHookBackend::new().with_remote_failures(vec!["remote-host".into()]);
        let target = DeployTarget::new("remote-host");
        let stage = HookStage::PostDeploy;
        let hooks = [HookConfig::test_fixture(
            "check",
            stage,
            HookLocation::Remote,
            "check",
        )];

        let missing = run_stage(&backend, &hooks, stage, None).await.unwrap_err();
        assert!(matches!(
            missing,
            crate::error::SnowError::Deploy(DeployError::Failed { .. })
        ));
        assert!(backend.get_executed_hooks().is_empty());

        let failure = run_stage(&backend, &hooks, stage, Some(&target))
            .await
            .unwrap_err();
        assert!(matches!(
            failure,
            crate::error::SnowError::Deploy(DeployError::CommandFailed { exit_code: 1, .. })
        ));
    }

    #[tokio::test]
    async fn mandatory_failure_stops_the_stage_and_optional_failure_continues() {
        let stage = HookStage::PreDeploy;
        for optional in [false, true] {
            let backend = MockHookBackend::new().with_local_failures(vec!["fail".into()]);
            let mut hooks = ["a", "b", "c"]
                .map(|name| HookConfig::test_fixture(name, stage, HookLocation::Local, name));
            hooks[1].command = "fail".into();
            hooks[1].continue_on_failure = optional;
            let result = run_stage(&backend, &hooks, stage, None).await;
            assert_eq!(result.is_ok(), optional);
            assert_eq!(
                backend.get_executed_hooks().len(),
                if optional { 3 } else { 2 }
            );
        }
    }

    #[tokio::test]
    async fn failed_hook_preserves_command_exit_code_and_output() {
        let backend = SystemHookBackend::new(None, OutputMode::Capture);
        let stage = HookStage::PreDeploy;
        let command = "printf progress; printf detail >&2; exit 7";
        let hook = HookConfig::test_fixture("check", stage, HookLocation::Local, command);
        let error = run_stage(&backend, &[hook], stage, None).await.unwrap_err();
        let crate::error::SnowError::Deploy(DeployError::CommandFailed {
            host,
            command: reported,
            exit_code,
            stdout,
            stderr,
        }) = error
        else {
            panic!("unexpected error: {error:?}")
        };
        assert_eq!(host, "test-host");
        assert_eq!(reported, format!("Hook 'check' (pre-deploy): {command}"));
        assert_eq!(exit_code, 7);
        assert_eq!(stdout, "progress");
        assert_eq!(stderr, "detail");
    }

    #[tokio::test]
    async fn retries_stop_on_success_or_at_the_configured_limit() {
        let target = DeployTarget::new("test-host");
        let stage = HookStage::PreDeploy;
        for location in [HookLocation::Local, HookLocation::Remote] {
            // Initial failures, allowed retries, continue on failure, attempts, stage success.
            for (failures, retries, optional, attempts, success) in [
                (0, 2, false, 1, true),
                (2, 2, false, 3, true),
                (10, 2, false, 3, false),
                (1, 0, false, 1, false),
                (10, 2, true, 3, true),
            ] {
                let backend = MockHookBackend::new().with_fail_n_times("check", failures);
                let hook = HookConfig {
                    retries,
                    retry_delay: 0,
                    continue_on_failure: optional,
                    ..HookConfig::test_fixture("check", stage, location, "check")
                };
                let result = run_stage(&backend, &[hook], stage, Some(&target)).await;
                assert_eq!(
                    result.is_ok(),
                    success,
                    "{location:?}, {failures} initial failures"
                );
                assert_eq!(backend.get_executed_hooks().len(), attempts);
            }
        }
    }

    #[tokio::test]
    async fn hook_environment_preserves_literals_and_applies_overrides_in_order() {
        let backend = SystemHookBackend::new(None, OutputMode::Capture);
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.env");
        let second = dir.path().join("second.env");
        let value = "prefix; $(printf substituted) `printf evaluated` 'quoted' | tail";
        std::fs::write(&first, format!("LITERAL={value}\nPRIORITY=first\n")).unwrap();
        std::fs::write(&second, "PRIORITY=second\nEXPLICIT=from_file\n").unwrap();
        let mut hook = HookConfig::test_fixture(
            "check",
            HookStage::PreDeploy,
            HookLocation::Local,
            r#"test "$LITERAL" = "$EXPECTED" && test "$PRIORITY" = second &&
               test "$EXPLICIT" = from_config && test "$SNOW_HOSTNAME" = test-host"#,
        );
        hook.environment_files = vec![first, second];
        hook.environment
            .insert("EXPLICIT".into(), "from_config".into());
        hook.environment.insert("EXPECTED".into(), value.into());
        run_stage(&backend, &[hook], HookStage::PreDeploy, None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn missing_environment_file_obeys_continue_on_failure() {
        let backend = MockHookBackend::new();
        let dir = tempfile::tempdir().unwrap();
        let mut hook = drain_hook();
        hook.environment_files.push(dir.path().join("missing.env"));
        let error = run_stage(&backend, std::slice::from_ref(&hook), hook.stage, None)
            .await
            .unwrap_err();
        assert!(matches!(
            &error,
            crate::error::SnowError::Io(crate::error::IoError::HookEnvFile { .. })
        ));
        assert!(miette::Diagnostic::help(&error)
            .unwrap()
            .to_string()
            .contains("agenix or sops-nix"));
        assert!(backend.get_executed_hooks().is_empty());

        hook.continue_on_failure = true;
        run_stage(&backend, &[hook], HookStage::PreDeploy, None)
            .await
            .unwrap();
        assert_eq!(backend.get_executed_hooks().len(), 1);
    }

    #[test]
    fn test_load_env_file_parsing() {
        struct TestCase {
            name: &'static str,
            content: &'static str,
            expected: Vec<(&'static str, &'static str)>,
        }

        let test_cases = [
            TestCase {
                name: "basic key-value pairs",
                content: "KEY1=value1\nKEY2=value2\n",
                expected: vec![("KEY1", "value1"), ("KEY2", "value2")],
            },
            TestCase {
                name: "comments are ignored",
                content: "# This is a comment\nKEY=value\n# Another comment\n",
                expected: vec![("KEY", "value")],
            },
            TestCase {
                name: "empty lines are ignored",
                content: "KEY1=value1\n\n\nKEY2=value2\n\n",
                expected: vec![("KEY1", "value1"), ("KEY2", "value2")],
            },
            TestCase {
                name: "invalid lines are skipped",
                content: "KEY=value\ninvalid_line_no_equals\nKEY2=value2\n",
                expected: vec![("KEY", "value"), ("KEY2", "value2")],
            },
            TestCase {
                name: "values can contain equals signs",
                content: "KEY=value=with=equals\n",
                expected: vec![("KEY", "value=with=equals")],
            },
            TestCase {
                name: "whitespace is trimmed from keys and values",
                content: "  KEY1  =  value1  \n\tKEY2\t=\tvalue2\t\n",
                expected: vec![("KEY1", "value1"), ("KEY2", "value2")],
            },
            TestCase {
                name: "values can contain spaces",
                content: "MESSAGE=Hello World\n",
                expected: vec![("MESSAGE", "Hello World")],
            },
        ];

        let temp_dir = tempfile::tempdir().unwrap();

        for (idx, test_case) in test_cases.iter().enumerate() {
            let temp_file = temp_dir
                .path()
                .join(format!("test_env_parsing_{}.env", idx));
            std::fs::write(&temp_file, test_case.content).unwrap();

            let result = load_env_file(&temp_file).unwrap();

            assert_eq!(
                result.len(),
                test_case.expected.len(),
                "Failed case '{}': expected {} entries, got {}",
                test_case.name,
                test_case.expected.len(),
                result.len()
            );

            for (key, expected_value) in &test_case.expected {
                assert_eq!(
                    result.get(*key),
                    Some(&expected_value.to_string()),
                    "Failed case '{}': key '{}' mismatch",
                    test_case.name,
                    key
                );
            }
        }
    }

    #[test]
    fn test_load_env_file_not_found() {
        let result = load_env_file(std::path::Path::new("/nonexistent/file.env"));

        let error = result.unwrap_err();
        assert!(matches!(
            &error,
            crate::error::SnowError::Io(crate::error::IoError::HookEnvFile { path, .. })
                if path == std::path::Path::new("/nonexistent/file.env")
        ));
        assert_eq!(
            error.to_string(),
            "Failed to read hook environment file '/nonexistent/file.env'"
        );
    }

    #[test]
    fn test_load_env_file_preserves_shell_metacharacters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("env");
        for value in [
            "$(printf command)",
            "`printf command`",
            "; echo command",
            "value && echo command",
            "value | cat",
            "'value'; echo command",
            "\"value\"; echo command",
        ] {
            std::fs::write(&path, format!("KEY={value}\n")).unwrap();
            assert_eq!(load_env_file(&path).unwrap()["KEY"], value);
        }
    }

    #[test]
    fn test_load_env_file_with_unicode() {
        let temp_dir = tempfile::tempdir().unwrap();
        let temp_file = temp_dir.path().join("test_env_unicode.env");

        std::fs::write(&temp_file, "GREETING=Hello 世界\nEMOJI=🚀\nARROW=→\n").unwrap();

        let result = load_env_file(&temp_file).unwrap();

        assert_eq!(result.get("GREETING"), Some(&"Hello 世界".to_string()));
        assert_eq!(result.get("EMOJI"), Some(&"🚀".to_string()));
        assert_eq!(result.get("ARROW"), Some(&"→".to_string()));
    }

    #[test]
    fn test_load_env_file_large_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let temp_file = temp_dir.path().join("test_env_large.env");

        let mut content = String::new();
        for i in 0..10000 {
            content.push_str(&format!("KEY{}=value{}\n", i, i));
        }

        std::fs::write(&temp_file, &content).unwrap();

        let result = load_env_file(&temp_file).unwrap();

        assert_eq!(result.len(), 10000);
        assert_eq!(result.get("KEY0"), Some(&"value0".to_string()));
        assert_eq!(result.get("KEY9999"), Some(&"value9999".to_string()));
    }

    #[test]
    fn test_load_env_file_with_newlines_in_values() {
        let temp_dir = tempfile::tempdir().unwrap();
        let temp_file = temp_dir.path().join("test_env_newlines.env");

        std::fs::write(
            &temp_file,
            "KEY1=value with\nnewline should only get first part\nKEY2=second value\n",
        )
        .unwrap();

        let result = load_env_file(&temp_file).unwrap();

        assert_eq!(result.get("KEY1"), Some(&"value with".to_string()));
        assert_eq!(result.get("KEY2"), Some(&"second value".to_string()));
    }
}
