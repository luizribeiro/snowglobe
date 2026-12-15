use super::{HookBackend, HookResult};
use crate::backends::deploy::DeployTarget;
use crate::error::Result;
use crate::hooks::{HookConfig, HookLocation, HookStage};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

/// One hook invocation, including retries.
type ExecutedHook = (String, HookStage, HookLocation, String);

#[derive(Debug, Default)]
pub struct MockHookBackend {
    /// Commands that should fail when executed locally
    local_failures: Vec<String>,
    /// Hostnames where remote hooks should fail
    remote_failures: Vec<String>,
    /// Track executed hooks: (hostname, stage, location, command)
    executed_hooks: Mutex<Vec<ExecutedHook>>,
    /// Commands that should fail a specific number of times before succeeding
    /// Key: command substring, Value: number of times to fail
    fail_n_times: HashMap<String, u32>,
    /// Track how many times each command has been attempted (for fail_n_times)
    attempt_counters: Mutex<HashMap<String, u32>>,
    /// How long each hook takes, so concurrent hooks visibly overlap
    delay: Duration,
}

impl MockHookBackend {
    /// Create a new MockHookBackend with default behavior (all hooks succeed)
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// Configure local commands that should fail
    pub fn with_local_failures(mut self, commands: Vec<String>) -> Self {
        self.local_failures = commands;
        self
    }

    /// Configure hostnames where remote hooks should fail
    pub fn with_remote_failures(mut self, hostnames: Vec<String>) -> Self {
        self.remote_failures = hostnames;
        self
    }

    /// Match by substring, counting attempts separately for each full command.
    pub fn with_fail_n_times(mut self, command_substring: &str, fail_count: u32) -> Self {
        self.fail_n_times
            .insert(command_substring.to_string(), fail_count);
        self
    }

    /// Get list of all executed hooks for assertions
    pub fn get_executed_hooks(&self) -> Vec<ExecutedHook> {
        self.executed_hooks.lock().unwrap().clone()
    }

    /// Record a hook execution
    fn record_execution(
        &self,
        hostname: &str,
        stage: HookStage,
        location: HookLocation,
        command: &str,
    ) {
        self.executed_hooks.lock().unwrap().push((
            hostname.to_string(),
            stage,
            location,
            command.to_string(),
        ));
    }

    /// Check if a command should fail (used for both local and remote hooks)
    fn should_fail_command(&self, command: &str) -> bool {
        // Check fail_n_times first (for retry testing)
        for (cmd_substring, max_failures) in &self.fail_n_times {
            if command.contains(cmd_substring) {
                let mut counters = self.attempt_counters.lock().unwrap();
                let attempt = counters.entry(command.to_string()).or_insert(0);
                *attempt += 1;
                return *attempt <= *max_failures;
            }
        }

        // Fall back to permanent failures (local_failures works for both local and remote)
        self.local_failures.iter().any(|cmd| command.contains(cmd))
    }

    /// Check if a remote hook should fail for this hostname
    fn should_fail_remote(&self, hostname: &str) -> bool {
        self.remote_failures.iter().any(|host| host == hostname)
    }
}

#[async_trait]
impl HookBackend for MockHookBackend {
    async fn execute_local(
        &self,
        hook: &HookConfig,
        env: &HashMap<String, String>,
    ) -> Result<HookResult> {
        let hostname = env
            .get("SNOW_HOSTNAME")
            .map(|s| s.as_str())
            .unwrap_or("unknown");

        self.record_execution(hostname, hook.stage, HookLocation::Local, &hook.command);
        tokio::time::sleep(self.delay).await;

        if self.should_fail_command(&hook.command) {
            Ok(HookResult::failure(
                Some(1),
                String::new(),
                format!("Mock local hook failed: {}", hook.command),
                Duration::from_millis(10),
            ))
        } else {
            Ok(HookResult::success(
                format!("Mock local hook executed: {}", hook.command),
                String::new(),
                Duration::from_millis(10),
            ))
        }
    }

    async fn execute_remote(
        &self,
        target: &DeployTarget,
        hook: &HookConfig,
        _env: &HashMap<String, String>,
    ) -> Result<HookResult> {
        self.record_execution(
            &target.hostname,
            hook.stage,
            HookLocation::Remote,
            &hook.command,
        );
        tokio::time::sleep(self.delay).await;

        // Check command-based failures (including fail_n_times) OR hostname-based failures
        if self.should_fail_command(&hook.command) || self.should_fail_remote(&target.hostname) {
            Ok(HookResult::failure(
                Some(1),
                String::new(),
                format!(
                    "Mock remote hook failed on {}: {}",
                    target.hostname, hook.command
                ),
                Duration::from_millis(10),
            ))
        } else {
            Ok(HookResult::success(
                format!(
                    "Mock remote hook executed on {}: {}",
                    target.hostname, hook.command
                ),
                String::new(),
                Duration::from_millis(10),
            ))
        }
    }
}
