use crate::marks;
use crate::plural::plural;
use clap::Args;
use console::style;
use futures::{stream, StreamExt};
use snowlib::error::summary::error_summary;
use snowlib::{Flake, NixBackend, OutputMode, Result, StorePath};

/// Build the NixOS and nix-darwin configurations of one or more hosts
#[derive(Debug, Args)]
pub struct BuildArgs {
    #[command(flatten)]
    pub selection: crate::host_selection::HostSelectionArgs,

    /// Suppress subprocess output
    #[arg(short, long)]
    pub quiet: bool,

    /// Maximum number of hosts to build in parallel (must be at least 1)
    #[arg(long, default_value = "3", value_parser = clap::value_parser!(u32).range(1..))]
    pub concurrency: u32,
}

#[derive(Debug)]
struct BuildResult {
    hostname: String,
    result: Result<StorePath>,
}

/// Each host's outcome and the totals, worded like `snow deploy`'s report.
/// A failure shows only its cause: the build's output was already shown
/// unless `--quiet` asked to hide it.
fn report(results: &[BuildResult]) -> String {
    let mut lines: Vec<String> = results.iter().map(host_line).collect();
    lines.push(String::new());
    lines.push(totals(results));
    lines.join("\n")
}

fn host_line(result: &BuildResult) -> String {
    match &result.result {
        Ok(store_path) => format!(
            "  {} {} {}",
            marks::success(),
            result.hostname,
            style(store_path.as_str()).dim()
        ),
        Err(error) => format!(
            "  {} {}: {}",
            marks::failure(),
            result.hostname,
            error_summary(&error.to_string())
        ),
    }
}

fn totals(results: &[BuildResult]) -> String {
    let total = results.len();
    let failed = results.iter().filter(|r| r.result.is_err()).count();
    match (failed, total) {
        (0, 1) => style("✓ 1 host built").green().bold().to_string(),
        (0, _) => style(format!("✓ All {total} hosts built"))
            .green()
            .bold()
            .to_string(),
        _ => style(format!(
            "✗ {}/{total} built, {failed} failed",
            total - failed
        ))
        .red()
        .bold()
        .to_string(),
    }
}

impl BuildArgs {
    pub async fn run(self, flake: &Flake) -> Result<()> {
        let nix_backend = snowlib::SystemNixBackend::new().without_hooks();

        let output_mode = if self.quiet {
            OutputMode::Capture
        } else {
            OutputMode::Inherit
        };

        let hostnames = self.selection.resolve(flake, &nix_backend).await?;

        let host_metadata = nix_backend.load_host_metadata(flake, &hostnames).await?;

        println!(
            "Building {} {} with concurrency {}...",
            host_metadata.len(),
            plural(host_metadata.len(), "host", "hosts"),
            self.concurrency
        );

        let results = build_hosts(
            &nix_backend,
            flake,
            host_metadata,
            output_mode,
            self.concurrency as usize,
        )
        .await;

        if !results.is_empty() {
            println!("\n{}", report(&results));
        }

        match failure_error(&results) {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }
}

async fn build_hosts(
    nix_backend: &dyn NixBackend,
    flake: &Flake,
    host_metadata: Vec<snowlib::HostMetadata>,
    output_mode: OutputMode,
    concurrency: usize,
) -> Vec<BuildResult> {
    stream::iter(host_metadata)
        .map(|host| async move {
            let result = nix_backend
                .build_host(flake, &host.name, host.system_type, output_mode)
                .await;
            BuildResult {
                hostname: host.name,
                result,
            }
        })
        .buffer_unordered(concurrency)
        .collect()
        .await
}

fn failure_error(results: &[BuildResult]) -> Option<snowlib::error::DeployError> {
    let failed: Vec<String> = results
        .iter()
        .filter(|r| r.result.is_err())
        .map(|r| format!("{} ({})", r.hostname, snowlib::PipelineStep::Build))
        .collect();
    if failed.is_empty() {
        return None;
    }
    Some(snowlib::error::DeployError::HostsFailed {
        total: results.len(),
        failed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{fixtures_dir, snow_cmd, snow_cmd_on};
    use predicates::prelude::*;

    #[tokio::test(start_paused = true)]
    async fn builds_fill_the_available_slots_and_keep_going_after_failure() {
        use tokio::time::{Duration, Instant};
        let names = ["alpha", "bravo", "charlie"];
        let backend = snowlib::MockNixBackend::new()
            .with_hosts(&names)
            .with_build_failures(vec!["alpha".into()])
            .with_build_delays(
                names
                    .map(|name| (name.to_owned(), Duration::from_secs(1)))
                    .into(),
            );
        let flake = Flake::new(Some(fixtures_dir().to_str().unwrap())).unwrap();
        let hosts = backend
            .load_host_metadata(&flake, &names.map(String::from))
            .await
            .unwrap();

        let start = Instant::now();
        let results = build_hosts(&backend, &flake, hosts, OutputMode::Capture, 2).await;
        // Three one-second builds in two slots must take two rounds of virtual time.
        assert_eq!(start.elapsed(), Duration::from_secs(2));
        assert_eq!(results.len(), 3);
        for result in results {
            assert_eq!(result.result.is_err(), result.hostname == "alpha");
        }
    }

    fn build_result(hostname: &str, ok: bool) -> BuildResult {
        BuildResult {
            hostname: hostname.to_string(),
            result: if ok {
                Ok(StorePath::new(format!(
                    "/nix/store/3xv9d1x5qzl1-nixos-system-{hostname}-26.05"
                )))
            } else {
                Err(snowlib::error::NixError::BuildFailed {
                    host: hostname.to_string(),
                    stderr: "error: builder for wine-wow-staging-10.12 failed".to_string(),
                }
                .into())
            },
        }
    }

    fn plain_report(results: &[BuildResult]) -> String {
        console::strip_ansi_codes(&report(results)).to_string()
    }

    #[test]
    fn test_report_shows_each_failure_by_its_cause() {
        let results = vec![
            build_result("bravo", true),
            build_result("raven", false),
            build_result("spruce", true),
        ];

        assert_eq!(
            plain_report(&results),
            "  ✓ bravo /nix/store/3xv9d1x5qzl1-nixos-system-bravo-26.05\n\
             \x20 ✗ raven: builder for wine-wow-staging-10.12 failed\n\
             \x20 ✓ spruce /nix/store/3xv9d1x5qzl1-nixos-system-spruce-26.05\n\
             \n\
             ✗ 2/3 built, 1 failed"
        );
    }

    #[test]
    fn test_report_totals_when_every_build_succeeds() {
        let one = vec![build_result("bravo", true)];
        let two = vec![build_result("bravo", true), build_result("spruce", true)];

        assert!(plain_report(&one).ends_with("\n\n✓ 1 host built"));
        assert!(plain_report(&two).ends_with("\n\n✓ All 2 hosts built"));
    }

    #[test]
    fn test_failure_error_names_failed_builds() {
        let results = vec![
            build_result("bravo", true),
            build_result("raven", false),
            build_result("spruce", true),
        ];

        assert_eq!(
            failure_error(&results).unwrap().to_string(),
            "1 of 3 hosts failed: raven (build)"
        );
    }

    #[test]
    fn test_failure_error_lists_every_failed_build() {
        let results = vec![
            build_result("bravo", false),
            build_result("raven", false),
            build_result("spruce", true),
        ];

        assert_eq!(
            failure_error(&results).unwrap().to_string(),
            "2 of 3 hosts failed: bravo (build), raven (build)"
        );
    }

    #[test]
    fn test_no_failure_error_when_all_builds_succeed() {
        let results = vec![build_result("bravo", true), build_result("spruce", true)];

        assert!(failure_error(&results).is_none());
    }

    #[test]
    fn test_build_invalid_host() {
        snow_cmd()
            .arg("build")
            .arg("nonexistent")
            .assert()
            .failure()
            .stderr(predicate::str::contains("Unknown host: nonexistent"))
            .stderr(predicate::str::contains("nonexistent"));
    }

    #[test]
    fn test_build_with_filter_and_nonexistent_host() {
        snow_cmd()
            .arg("build")
            .arg("-e")
            .arg("config: config.services.postgresql.enable or false")
            .arg("nonexistent")
            .assert()
            .failure()
            .stderr(predicate::str::contains("Unknown host: nonexistent"))
            .stderr(predicate::str::contains("nonexistent"));
    }

    #[test]
    fn test_build_with_invalid_filter() {
        snow_cmd()
            .arg("build")
            .arg("-e")
            .arg("config: { invalid syntax")
            .assert()
            .failure()
            .stderr(predicate::str::contains(
                "Failed to evaluate Nix expression",
            ));
    }

    #[test]
    fn test_build_intersection_filter_and_explicit_hosts() {
        // Test that combining filter with explicit hosts returns intersection
        // hedgehog and osprey have postgresql, nuthatch does not
        snow_cmd()
            .arg("build")
            .arg("-e")
            .arg("config: config.services.postgresql.enable or false")
            .arg("hedgehog")
            .arg("nuthatch")
            .assert()
            .failure() // Build will fail (unbuildable test flake), but we can check the host selection
            .stdout(predicate::str::contains("Building 1 host")); // Only hedgehog matches both filter AND explicit list
    }

    #[test]
    fn test_build_empty_intersection() {
        // Test that when no hosts match both filter and explicit list, we get 0 hosts
        // wren doesn't have postgresql
        snow_cmd()
            .arg("build")
            .arg("-e")
            .arg("config: config.services.postgresql.enable or false")
            .arg("wren")
            .assert()
            .success() // 0 hosts to build = success
            .stdout(predicate::str::contains("Building 0 host"))
            .stdout(predicate::str::contains("built").not());
    }

    #[test]
    fn test_build_with_phase_production() {
        // hedgehog and nuthatch have phase=production
        snow_cmd()
            .arg("build")
            .arg("--phase")
            .arg("production")
            .assert()
            .failure() // Build will fail (unbuildable flake)
            .stdout(predicate::str::contains("Building 2 host"));
    }

    #[test]
    fn test_build_with_phase_staging() {
        // Only osprey has phase=staging
        snow_cmd()
            .arg("build")
            .arg("--phase")
            .arg("staging")
            .assert()
            .failure()
            .stdout(predicate::str::contains("Building 1 host"));
    }

    #[test]
    fn test_build_with_multiple_phases() {
        // production (hedgehog, nuthatch) + staging (osprey) = 3 hosts
        snow_cmd()
            .arg("build")
            .arg("--phases")
            .arg("production,staging")
            .assert()
            .failure()
            .stdout(predicate::str::contains("Building 3 host"));
    }

    #[test]
    fn test_build_with_tag_web() {
        // hedgehog and osprey have tag=web
        snow_cmd()
            .arg("build")
            .arg("--tag")
            .arg("web")
            .assert()
            .failure()
            .stdout(predicate::str::contains("Building 2 host"));
    }

    #[test]
    fn test_build_with_multiple_tags() {
        // web (hedgehog, osprey) + database (nuthatch) = 3 hosts
        snow_cmd()
            .arg("build")
            .arg("--tags")
            .arg("web,database")
            .assert()
            .failure()
            .stdout(predicate::str::contains("Building 3 host"));
    }

    #[test]
    fn test_build_phase_with_explicit_hosts() {
        // Test intersection: --phase production + explicit hosts (hedgehog, wren)
        // Only hedgehog matches both (wren is dev phase)
        snow_cmd()
            .arg("build")
            .arg("--phase")
            .arg("production")
            .arg("hedgehog")
            .arg("wren")
            .assert()
            .failure()
            .stdout(predicate::str::contains("Building 1 host"));
    }

    #[test]
    fn test_build_tag_with_explicit_hosts() {
        // Test intersection: --tag web + explicit hosts (hedgehog, nuthatch, wren)
        // Only hedgehog matches both (nuthatch has database tag, wren has test tag)
        snow_cmd()
            .arg("build")
            .arg("--tag")
            .arg("web")
            .arg("hedgehog")
            .arg("nuthatch")
            .arg("wren")
            .assert()
            .failure()
            .stdout(predicate::str::contains("Building 1 host"));
    }

    #[test]
    fn test_build_reads_hosts_without_building_their_hooks() {
        snow_cmd_on(&fixtures_dir().join("list"))
            .args(["build", "bravo"])
            .assert()
            .failure()
            .stdout(predicate::str::contains("Building 1 host"))
            .stderr(predicate::str::contains("snowglobe-hooks").not());
    }
}
