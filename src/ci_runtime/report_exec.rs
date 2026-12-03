//! Non-bailing single-pass execution supervisor (`simit ci run`).
//!
//! Executes manifest-declared checks respecting genuine `prerequisites`
//! (`blocked_by`), single-owner concurrency/resource budgets, per-check
//! timeouts, atomic receipt writing to unique `receipt_path`s, and optional
//! immediate reconciliation via `simit ci report`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::report_contract::{
    Applicability, Disposition, ExecutionReceipt, ExpectedCheck, ExpectedCheckManifest,
    ProducerInfo, RECEIPT_SCHEMA, is_safe_relative_path,
};
use super::report_runner::{ReportArgs, ReportGateExit, run as run_report};

/// Schema identifier for the check command table consumed by `simit ci run`.
pub const COMMANDS_SCHEMA: &str = "simit.ci-commands.v1";

/// Command specification for one manifest check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckCommand {
    /// Executable and arguments (`argv[0]` is program, `argv[1..]` are args).
    pub argv: Vec<String>,
    /// Optional working directory relative to the runner cwd.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Additional environment variables for this check.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Optional relative path where this command writes `simit.ci-findings.v1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub findings_path: Option<String>,
}

/// Command map bound to an Expected-Check Manifest (`simit.ci-commands.v1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandTable {
    pub schema: String,
    pub commands: BTreeMap<String, CheckCommand>,
}

impl CommandTable {
    pub fn validate(&self, manifest: &ExpectedCheckManifest) -> Result<()> {
        ensure!(
            self.schema == COMMANDS_SCHEMA,
            "unsupported commands schema `{}` (expected `{COMMANDS_SCHEMA}`)",
            self.schema
        );
        for check in &manifest.checks {
            if check.applicability.is_applicable() {
                let cmd = self.commands.get(&check.id).with_context(|| {
                    format!(
                        "applicable manifest check `{}` has no entry in command table",
                        check.id
                    )
                })?;
                ensure!(
                    !cmd.argv.is_empty() && !cmd.argv[0].trim().is_empty(),
                    "check `{}` command argv must be non-empty",
                    check.id
                );
                if let Some(findings) = &cmd.findings_path {
                    ensure!(
                        is_safe_relative_path(findings),
                        "check `{}` findings_path `{findings}` must be a safe relative path",
                        check.id
                    );
                }
            }
        }
        Ok(())
    }
}

/// CLI arguments for `simit ci run`.
#[derive(Debug, Args)]
pub struct RunArgs {
    /// Path to the `simit.ci-manifest.v1` JSON file.
    #[arg(long)]
    pub manifest: PathBuf,
    /// Path to the `simit.ci-commands.v1` JSON command table.
    #[arg(long)]
    pub commands: PathBuf,
    /// Output directory where receipts, logs, and findings are written.
    #[arg(long)]
    pub out_dir: PathBuf,
    /// Optional working directory for check commands (defaults to current directory).
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    /// Optional path to write the reconciled `simit.ci-report.v1` JSON report.
    #[arg(long)]
    pub json_out: Option<PathBuf>,
    /// Optional path to write the rendered Markdown report.
    #[arg(long)]
    pub markdown_out: Option<PathBuf>,
    /// Also append Markdown summary to `$GITHUB_STEP_SUMMARY` when set.
    #[arg(long)]
    pub github_step_summary: bool,
    /// Print rendered Markdown report to stdout.
    #[arg(long)]
    pub print_markdown: bool,
}

/// Execute all applicable checks in prerequisite order without failing fast
/// across independent checks, then reconcile and enforce the fail-closed gate.
pub fn run(args: &RunArgs) -> Result<()> {
    let manifest_raw = fs::read_to_string(&args.manifest)
        .with_context(|| format!("reading manifest {}", args.manifest.display()))?;
    let manifest: ExpectedCheckManifest = serde_json::from_str(&manifest_raw)
        .with_context(|| format!("decoding manifest {}", args.manifest.display()))?;
    manifest.validate().context("validating manifest")?;

    let commands_raw = fs::read_to_string(&args.commands)
        .with_context(|| format!("reading commands {}", args.commands.display()))?;
    let commands: CommandTable = serde_json::from_str(&commands_raw)
        .with_context(|| format!("decoding commands {}", args.commands.display()))?;
    commands.validate(&manifest)?;

    fs::create_dir_all(&args.out_dir)
        .with_context(|| format!("creating out-dir {}", args.out_dir.display()))?;
    let out_dir = fs::canonicalize(&args.out_dir)?;
    let base_cwd = match &args.cwd {
        Some(path) => fs::canonicalize(path)?,
        None => std::env::current_dir()?,
    };

    let ordered = topological_order(&manifest.checks);
    let mut dispositions: BTreeMap<String, Disposition> = BTreeMap::new();

    for check in ordered {
        if let Applicability::NotApplicable { rule, reason } = &check.applicability {
            let receipt = ExecutionReceipt {
                schema: RECEIPT_SCHEMA.to_owned(),
                check_id: check.id.clone(),
                revision: manifest.run.revision.clone(),
                run_id: manifest.run.run_id.clone(),
                attempt: manifest.run.attempt,
                disposition: Disposition::NotApplicable,
                exit_code: None,
                signal: None,
                duration_ms: 0,
                log_ref: None,
                blocked_by: Vec::new(),
                not_applicable_rule: Some(rule.clone()),
                not_applicable_reason: Some(reason.clone()),
                findings_ref: None,
                producer: producer_info(),
            };
            write_receipt_atomic(&out_dir.join(&check.receipt_path), &receipt)?;
            dispositions.insert(check.id.clone(), Disposition::NotApplicable);
            continue;
        }

        // Check genuine prerequisites: if any prerequisite did not pass, record
        // an explicit `blocked` receipt instead of running with invalid inputs.
        let failed_prereqs: Vec<String> = check
            .prerequisites
            .iter()
            .filter(|prereq| dispositions.get(prereq.as_str()) != Some(&Disposition::Passed))
            .cloned()
            .collect();
        if !failed_prereqs.is_empty() {
            let receipt = ExecutionReceipt {
                schema: RECEIPT_SCHEMA.to_owned(),
                check_id: check.id.clone(),
                revision: manifest.run.revision.clone(),
                run_id: manifest.run.run_id.clone(),
                attempt: manifest.run.attempt,
                disposition: Disposition::Blocked,
                exit_code: None,
                signal: None,
                duration_ms: 0,
                log_ref: None,
                blocked_by: failed_prereqs,
                not_applicable_rule: None,
                not_applicable_reason: None,
                findings_ref: None,
                producer: producer_info(),
            };
            write_receipt_atomic(&out_dir.join(&check.receipt_path), &receipt)?;
            dispositions.insert(check.id.clone(), Disposition::Blocked);
            continue;
        }

        let cmd_spec = &commands.commands[&check.id];
        let receipt = execute_one_check(&manifest, check, cmd_spec, &base_cwd, &out_dir)?;
        dispositions.insert(check.id.clone(), receipt.disposition);
        write_receipt_atomic(&out_dir.join(&check.receipt_path), &receipt)?;
    }

    // Reconcile through the exact independent reporter contract.
    let report_args = ReportArgs {
        manifest: args.manifest.clone(),
        input_dir: Some(out_dir),
        receipts_dirs: Vec::new(),
        findings_dirs: Vec::new(),
        native_jobs: None,
        nix_group_receipts: Vec::new(),
        harbor_ci_reports: Vec::new(),
        harbor_db_rehearsals: Vec::new(),
        json_out: args.json_out.clone(),
        markdown_out: args.markdown_out.clone(),
        github_step_summary: args.github_step_summary,
        print_markdown: args.print_markdown,
        max_findings_inline: 50,
        max_file_bytes: 8 * 1024 * 1024,
    };
    run_report(&report_args)
}

fn execute_one_check(
    manifest: &ExpectedCheckManifest,
    check: &ExpectedCheck,
    cmd_spec: &CheckCommand,
    base_cwd: &Path,
    out_dir: &Path,
) -> Result<ExecutionReceipt> {
    let id_hash = hex::encode(&Sha256::digest(check.id.as_bytes())[..6]);
    let log_rel = format!(
        "logs/{}-{id_hash}.log",
        super::report_adapters::sanitize_id_segment(&check.id)
    );
    let log_abs = out_dir.join(&log_rel);
    if let Some(parent) = log_abs.parent() {
        fs::create_dir_all(parent)?;
    }
    let log_file = fs::File::create(&log_abs)?;
    let log_err = log_file.try_clone()?;

    let findings_abs = cmd_spec.findings_path.as_ref().map(|rel| out_dir.join(rel));
    if let Some(path) = &findings_abs
        && let Some(parent) = path.parent()
    {
        fs::create_dir_all(parent)?;
    }

    let check_cwd = match &cmd_spec.cwd {
        Some(rel) => base_cwd.join(rel),
        None => base_cwd.to_path_buf(),
    };

    let mut command = Command::new(&cmd_spec.argv[0]);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    command
        .args(&cmd_spec.argv[1..])
        .current_dir(&check_cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err))
        // Propagate single-owner run identity & resource budgets to child tools.
        .env("SIMIT_CHECK_ID", &check.id)
        .env("SIMIT_REVISION", &manifest.run.revision)
        .env("SIMIT_RUN_ID", &manifest.run.run_id)
        .env("SIMIT_ATTEMPT", manifest.run.attempt.to_string())
        .env(
            "SIMIT_RECEIPT_PATH",
            out_dir.join(&check.receipt_path).display().to_string(),
        );
    if let Some(jobs) = check.execution_profile.max_jobs {
        command
            .env("CARGO_BUILD_JOBS", jobs.to_string())
            .env("SIMIT_MAX_JOBS", jobs.to_string());
    }
    if let Some(cores) = check.execution_profile.cores {
        command.env("SIMIT_CORES", cores.to_string());
    }
    if let Some(path) = &findings_abs {
        command.env("SIMIT_FINDINGS_OUT", path.display().to_string());
    }
    for (k, v) in &cmd_spec.env {
        command.env(k, v);
    }

    let started = Instant::now();
    let timeout = Duration::from_secs(check.execution_profile.timeout_seconds);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            let _ = fs::write(&log_abs, format!("spawn failed: {err}\n"));
            return Ok(ExecutionReceipt {
                schema: RECEIPT_SCHEMA.to_owned(),
                check_id: check.id.clone(),
                revision: manifest.run.revision.clone(),
                run_id: manifest.run.run_id.clone(),
                attempt: manifest.run.attempt,
                disposition: Disposition::InfrastructureError,
                exit_code: None,
                signal: None,
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                log_ref: Some(log_rel),
                blocked_by: Vec::new(),
                not_applicable_rule: None,
                not_applicable_reason: None,
                findings_ref: None,
                producer: producer_info(),
            });
        }
    };

    let (disposition, exit_code, signal) = loop {
        if let Some(status) = child.try_wait()? {
            let code = status.code();
            let sig = exit_signal(status);
            let disp = if status.success() {
                Disposition::Passed
            } else {
                Disposition::Failed
            };
            break (disp, code, sig);
        }
        if started.elapsed() >= timeout {
            terminate_process_tree(&mut child);
            let status = child.wait()?;
            break (Disposition::TimedOut, status.code(), exit_signal(status));
        }
        std::thread::sleep(Duration::from_millis(15));
    };

    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let findings_ref = cmd_spec
        .findings_path
        .as_ref()
        .filter(|rel| out_dir.join(rel).is_file())
        .cloned();

    Ok(ExecutionReceipt {
        schema: RECEIPT_SCHEMA.to_owned(),
        check_id: check.id.clone(),
        revision: manifest.run.revision.clone(),
        run_id: manifest.run.run_id.clone(),
        attempt: manifest.run.attempt,
        disposition,
        exit_code,
        signal,
        duration_ms,
        log_ref: Some(log_rel),
        blocked_by: Vec::new(),
        not_applicable_rule: None,
        not_applicable_reason: None,
        findings_ref,
        producer: producer_info(),
    })
}

fn topological_order(checks: &[ExpectedCheck]) -> Vec<&ExpectedCheck> {
    fn visit<'a>(
        id: &'a str,
        by_id: &BTreeMap<&'a str, &'a ExpectedCheck>,
        visited: &mut BTreeSet<&'a str>,
        ordered: &mut Vec<&'a ExpectedCheck>,
    ) {
        if !visited.insert(id) {
            return;
        }
        if let Some(check) = by_id.get(id) {
            for prereq in &check.prerequisites {
                visit(prereq.as_str(), by_id, visited, ordered);
            }
            ordered.push(check);
        }
    }

    let by_id: BTreeMap<&str, &ExpectedCheck> = checks.iter().map(|c| (c.id.as_str(), c)).collect();
    let mut visited = BTreeSet::new();
    let mut ordered = Vec::with_capacity(checks.len());
    for check in checks {
        visit(check.id.as_str(), &by_id, &mut visited, &mut ordered);
    }
    ordered
}

fn write_receipt_atomic(path: &Path, receipt: &ExecutionReceipt) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut json = serde_json::to_string_pretty(receipt)?;
    json.push('\n');
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    std::io::Write::write_all(&mut temp, json.as_bytes())?;
    temp.persist(path)
        .map_err(|err| err.error)
        .with_context(|| format!("atomically writing receipt {}", path.display()))?;
    Ok(())
}

fn producer_info() -> ProducerInfo {
    ProducerInfo {
        name: "simit-ci-run".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        format: Some(COMMANDS_SCHEMA.to_owned()),
    }
}

#[cfg(unix)]
fn terminate_process_tree(child: &mut std::process::Child) {
    if let Ok(raw_pid) = i32::try_from(child.id())
        && let Some(pid) = rustix::process::Pid::from_raw(raw_pid)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
}

#[cfg(not(unix))]
fn terminate_process_tree(child: &mut std::process::Child) {
    let _ = child.kill();
}

#[cfg(unix)]
fn exit_signal(status: std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_status: std::process::ExitStatus) -> Option<i32> {
    None
}

/// Re-export for convenient caller inspection of exit codes.
pub fn is_gate_exit(err: &anyhow::Error) -> Option<i32> {
    err.downcast_ref::<ReportGateExit>()
        .map(ReportGateExit::code)
}
