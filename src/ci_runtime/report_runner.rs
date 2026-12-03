//! Independent single-pass CI reporter (`simit ci report`).
//!
//! Runs strictly from bounded JSON artifacts without compiling the candidate
//! workspace or evaluating its flake. Any missing, malformed, stale, or
//! contradictory required evidence fails closed with an explicit disposition
//! and non-zero exit code.

use std::collections::BTreeSet;
use std::fmt::{self, Write as _};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use serde_json::Value;

use super::report_adapters::{
    adapt_harbor_ci_report, adapt_harbor_db_rehearsal, adapt_nix_group_receipt,
};
use super::report_contract::{
    ActionKind, DiagnosisStatus, Disposition, ExpectedCheckManifest, GroupedFinding,
    NativeJobOutcome, NativeJobStatus, QualificationVerdict, ReconciledReport,
};
use super::report_reconcile::{RawFindingsInput, RawReceiptInput, ReconcileInput, reconcile};

const DEFAULT_MAX_FINDINGS_INLINE: usize = 50;
const DEFAULT_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Typed exit code emitted by `simit ci report` (`1` = Failed, `2` = Incomplete).
#[derive(Debug)]
pub struct ReportGateExit {
    code: i32,
    message: String,
}

impl ReportGateExit {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn code(&self) -> i32 {
        self.code
    }
}

impl fmt::Display for ReportGateExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ReportGateExit {}

/// CLI arguments for `simit ci report`.
#[derive(Debug, Args)]
pub struct ReportArgs {
    /// Path to the `simit.ci-manifest.v1` expected-check manifest JSON.
    #[arg(long)]
    pub manifest: PathBuf,
    /// Optional root directory containing relative `receipt_path` and `findings_ref` files.
    #[arg(long)]
    pub input_dir: Option<PathBuf>,
    /// Additional directory to scan recursively for `*.receipt.json` files (repeatable).
    #[arg(long = "receipts-dir")]
    pub receipts_dirs: Vec<PathBuf>,
    /// Additional directory to scan recursively for `*.findings.json` files (repeatable).
    #[arg(long = "findings-dir")]
    pub findings_dirs: Vec<PathBuf>,
    /// Optional JSON file containing `NativeJobOutcome[]` or GitHub Actions `toJSON(needs)`.
    #[arg(long)]
    pub native_jobs: Option<PathBuf>,
    /// Existing `simit.nix-group.v1` receipt JSON to adapt into contract records (repeatable).
    #[arg(long = "nix-group-receipt")]
    pub nix_group_receipts: Vec<PathBuf>,
    /// Existing `harbor-ci --report` JSON to adapt into contract records (repeatable).
    #[arg(long = "harbor-ci-report")]
    pub harbor_ci_reports: Vec<PathBuf>,
    /// Existing `harbor-db.rehearsal-receipt.v1` JSON to adapt, formatted as `CHECK_ID=PATH` (repeatable).
    #[arg(long = "harbor-db-rehearsal")]
    pub harbor_db_rehearsals: Vec<String>,
    /// Write the reconciled `simit.ci-report.v1` JSON report atomically to this path.
    #[arg(long)]
    pub json_out: Option<PathBuf>,
    /// Write the rendered Markdown report atomically to this path.
    #[arg(long)]
    pub markdown_out: Option<PathBuf>,
    /// Also append the rendered Markdown report to `$GITHUB_STEP_SUMMARY` when set.
    #[arg(long)]
    pub github_step_summary: bool,
    /// Print the rendered Markdown report to stdout (defaults to true when no output files are set).
    #[arg(long)]
    pub print_markdown: bool,
    /// Maximum number of grouped findings rendered inline in Markdown (JSON always keeps all).
    #[arg(long, default_value_t = DEFAULT_MAX_FINDINGS_INLINE)]
    pub max_findings_inline: usize,
    /// Maximum bytes read from any single input JSON file.
    #[arg(long, default_value_t = DEFAULT_MAX_FILE_BYTES)]
    pub max_file_bytes: u64,
}

/// Execute `simit ci report`, guaranteeing a minimal fallback report and exit
/// code 2 on any catastrophic preflight error.
pub fn run(args: &ReportArgs) -> Result<()> {
    let outcome = execute(args);
    match outcome {
        Ok((report, markdown)) => {
            if let Some(path) = &args.json_out {
                let mut json = serde_json::to_string_pretty(&report)?;
                json.push('\n');
                write_atomic(path, json.as_bytes())?;
            }
            if let Some(path) = &args.markdown_out {
                write_atomic(path, markdown.as_bytes())?;
            }
            if args.github_step_summary
                && let Some(summary_path) = std::env::var_os("GITHUB_STEP_SUMMARY")
                && !summary_path.is_empty()
            {
                append_file(Path::new(&summary_path), markdown.as_bytes())?;
            }
            if args.print_markdown || (args.json_out.is_none() && args.markdown_out.is_none()) {
                print!("{markdown}");
            }
            if report.gate_exit_code == 0 {
                Ok(())
            } else {
                Err(ReportGateExit::new(
                    report.gate_exit_code,
                    format!(
                        "CI qualification {:?} (exit {}, {} raw finding(s), {} grouped)",
                        report.verdict,
                        report.gate_exit_code,
                        report.raw_findings.len(),
                        report.grouped_findings.len()
                    ),
                )
                .into())
            }
        }
        Err(error) => {
            if let Some(path) = &args.json_out {
                let fallback_report = build_preflight_fallback_report(&args.manifest, &error);
                if let Ok(mut json) = serde_json::to_string_pretty(&fallback_report) {
                    json.push('\n');
                    let _ = write_atomic(path, json.as_bytes());
                } else {
                    let _ = fs::remove_file(path);
                }
            }
            let fallback = render_fallback_markdown(&args.manifest, &error);
            if let Some(path) = &args.markdown_out {
                let _ = write_atomic(path, fallback.as_bytes());
            }
            if args.github_step_summary
                && let Some(summary_path) = std::env::var_os("GITHUB_STEP_SUMMARY")
                && !summary_path.is_empty()
            {
                let _ = append_file(Path::new(&summary_path), fallback.as_bytes());
            }
            if args.print_markdown || (args.json_out.is_none() && args.markdown_out.is_none()) {
                print!("{fallback}");
            }
            Err(ReportGateExit::new(
                QualificationVerdict::Incomplete.gate_exit_code(),
                format!("CI reporter preflight failed closed: {error:#}"),
            )
            .into())
        }
    }
}

/// Core library entry point for executing report collection and reconciliation.
pub fn execute(args: &ReportArgs) -> Result<(ReconciledReport, String)> {
    let manifest_raw = read_bounded_utf8(&args.manifest, args.max_file_bytes)
        .with_context(|| format!("reading manifest {}", args.manifest.display()))?;
    let manifest: ExpectedCheckManifest = serde_json::from_str(&manifest_raw)
        .with_context(|| format!("decoding manifest {}", args.manifest.display()))?;
    manifest.validate().context("validating manifest")?;

    let mut receipts = Vec::new();
    let mut findings = Vec::new();
    let mut seen_receipt_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut seen_findings_files: BTreeSet<PathBuf> = BTreeSet::new();

    if let Some(input_dir) = &args.input_dir {
        // Check every manifest-declared receipt_path directly first.
        for check in &manifest.checks {
            let candidate = input_dir.join(&check.receipt_path);
            if candidate.is_file() {
                let canon = fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
                if seen_receipt_files.insert(canon) {
                    let raw_json = read_bounded_utf8(&candidate, args.max_file_bytes)
                        .unwrap_or_else(|err| {
                            format!("{{\"__read_error__\": {:?}}}", err.to_string())
                        });
                    receipts.push(RawReceiptInput {
                        source_path: check.receipt_path.clone(),
                        expected_check_id: Some(check.id.clone()),
                        raw_json,
                    });
                }
            }
        }
        // Scan input_dir for any additional *.receipt.json and *.findings.json.
        scan_contract_files(
            input_dir,
            input_dir,
            ".receipt.json",
            args.max_file_bytes,
            &mut seen_receipt_files,
            &mut |rel, raw_json| {
                receipts.push(RawReceiptInput {
                    source_path: rel,
                    expected_check_id: None,
                    raw_json,
                });
            },
        )?;
        scan_contract_files(
            input_dir,
            input_dir,
            ".findings.json",
            args.max_file_bytes,
            &mut seen_findings_files,
            &mut |rel, raw_json| {
                findings.push(RawFindingsInput {
                    source_path: rel,
                    raw_json,
                });
            },
        )?;
        // Also load any safe relative `findings_ref` explicitly referenced by
        // collected receipts inside `input_dir`, even if its filename does not
        // end in `.findings.json`.
        let referenced_findings: Vec<String> = receipts
            .iter()
            .filter_map(|raw| {
                serde_json::from_str::<Value>(&raw.raw_json)
                    .ok()
                    .and_then(|v| {
                        v.get("findings_ref")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
            })
            .filter(|rel| super::report_contract::is_safe_relative_path(rel))
            .collect();
        for rel in referenced_findings {
            let candidate = input_dir.join(&rel);
            if candidate.is_file() {
                let canon = fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
                if seen_findings_files.insert(canon) {
                    let raw_json = read_bounded_utf8(&candidate, args.max_file_bytes)
                        .unwrap_or_else(|err| {
                            format!("{{\"__read_error__\": {:?}}}", err.to_string())
                        });
                    findings.push(RawFindingsInput {
                        source_path: rel,
                        raw_json,
                    });
                }
            }
        }
    }

    for dir in &args.receipts_dirs {
        if dir.exists() {
            scan_contract_files(
                dir,
                dir,
                ".receipt.json",
                args.max_file_bytes,
                &mut seen_receipt_files,
                &mut |rel, raw_json| {
                    receipts.push(RawReceiptInput {
                        source_path: rel,
                        expected_check_id: None,
                        raw_json,
                    });
                },
            )?;
        }
    }

    for dir in &args.findings_dirs {
        if dir.exists() {
            scan_contract_files(
                dir,
                dir,
                ".findings.json",
                args.max_file_bytes,
                &mut seen_findings_files,
                &mut |rel, raw_json| {
                    findings.push(RawFindingsInput {
                        source_path: rel,
                        raw_json,
                    });
                },
            )?;
        }
    }

    // Adapt existing upstream receipt formats into canonical records.
    for path in &args.nix_group_receipts {
        match adapt_nix_group_receipt(path, &manifest, args.max_file_bytes) {
            Ok(adapted) => {
                receipts.extend(adapted.receipts);
                findings.extend(adapted.findings);
            }
            Err(err) => {
                receipts.push(RawReceiptInput {
                    source_path: path.display().to_string(),
                    expected_check_id: None,
                    raw_json: format!("{{invalid nix-group receipt: {err}}}"),
                });
            }
        }
    }

    for path in &args.harbor_ci_reports {
        match adapt_harbor_ci_report(path, &manifest, &manifest.run, args.max_file_bytes) {
            Ok(adapted) => {
                receipts.extend(adapted.receipts);
                findings.extend(adapted.findings);
            }
            Err(err) => {
                receipts.push(RawReceiptInput {
                    source_path: path.display().to_string(),
                    expected_check_id: None,
                    raw_json: format!("{{invalid harbor-ci report: {err}}}"),
                });
            }
        }
    }

    for spec in &args.harbor_db_rehearsals {
        let Some((check_id, path_str)) = spec.split_once('=') else {
            bail!("--harbor-db-rehearsal expects CHECK_ID=PATH, got `{spec}`");
        };
        let path = Path::new(path_str);
        match adapt_harbor_db_rehearsal(path, check_id, &manifest.run, args.max_file_bytes) {
            Ok(adapted) => {
                receipts.extend(adapted.receipts);
                findings.extend(adapted.findings);
            }
            Err(err) => {
                receipts.push(RawReceiptInput {
                    source_path: path.display().to_string(),
                    expected_check_id: Some(check_id.to_owned()),
                    raw_json: format!("{{invalid harbor-db rehearsal receipt: {err}}}"),
                });
            }
        }
    }

    let native_jobs = match &args.native_jobs {
        Some(path) => parse_native_jobs(path, args.max_file_bytes)?,
        None => Vec::new(),
    };

    let report = reconcile(&ReconcileInput {
        manifest,
        receipts,
        findings,
        native_jobs,
    })?;
    let markdown = render_markdown(&report, args.max_findings_inline);
    Ok((report, markdown))
}

/// Render a reconciled report as concise, evidence-grounded Markdown.
pub fn render_markdown(report: &ReconciledReport, max_findings_inline: usize) -> String {
    let mut out = String::new();
    let verdict_badge = match report.verdict {
        QualificationVerdict::Passed => "PASSED",
        QualificationVerdict::Failed => "FAILED",
        QualificationVerdict::Incomplete => "INCOMPLETE (FAIL-CLOSED)",
    };

    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut blocked = 0usize;
    let mut incomplete = 0usize;
    let mut not_applicable = 0usize;
    for row in &report.accounting {
        match row.disposition {
            Disposition::Passed => passed += 1,
            Disposition::Failed => failed += 1,
            Disposition::Blocked => blocked += 1,
            Disposition::Cancelled | Disposition::TimedOut | Disposition::InfrastructureError => {
                incomplete += 1;
            }
            Disposition::NotApplicable => not_applicable += 1,
        }
    }

    writeln!(out, "## Single-Pass CI Qualification: {verdict_badge}").expect("write");
    writeln!(out).expect("write");
    writeln!(
        out,
        "- **Revision:** `{}` | **Run:** `{}` (attempt `{}`) | **Profile:** `{}` (`{}`)",
        report.run.revision,
        report.run.run_id,
        report.run.attempt,
        report.run.profile,
        report.run.event
    )
    .expect("write");
    writeln!(
        out,
        "- **Checks ({total} declared):** {passed} passed, {failed} failed, {blocked} blocked, {incomplete} incomplete/infra, {not_applicable} not applicable",
        total = report.accounting.len()
    )
    .expect("write");
    writeln!(
        out,
        "- **Findings:** {} grouped ({} raw) | **Gate exit code:** `{}`",
        report.grouped_findings.len(),
        report.raw_findings.len(),
        report.gate_exit_code
    )
    .expect("write");
    writeln!(out).expect("write");

    writeln!(out, "### Check Accounting").expect("write");
    writeln!(out).expect("write");
    writeln!(
        out,
        "| Check | Lane | Policy | Disposition | Exit | Duration | Findings | Notes |"
    )
    .expect("write");
    writeln!(out, "|---|---|---|---|---:|---:|---:|---|").expect("write");
    for row in &report.accounting {
        let policy = if row.required { "required" } else { "advisory" };
        let disp = format_disposition(row.disposition);
        let exit = row
            .exit_code
            .map_or_else(|| "-".to_owned(), |c| c.to_string());
        let dur = row
            .duration_ms
            .map_or_else(|| "-".to_owned(), format_duration_ms);
        let mut notes = Vec::new();
        if !row.blocked_by.is_empty() {
            notes.push(format!("blocked_by: {}", row.blocked_by.join(", ")));
        }
        if let Some(rule) = &row.not_applicable_rule {
            let reason = row.not_applicable_reason.as_deref().unwrap_or("");
            notes.push(format!("n/a ({rule}): {reason}"));
        }
        if !row.reconciliation_errors.is_empty() {
            notes.push(format!(
                "reconciliation: {}",
                row.reconciliation_errors.join("; ")
            ));
        }
        let notes_text = if notes.is_empty() {
            "-".to_owned()
        } else {
            escape_table_cell(&notes.join(" | "))
        };
        writeln!(
            out,
            "| `{}` | `{}` | {} | `{}` | {} | {} | {} | {} |",
            row.check_id, row.lane, policy, disp, exit, dur, row.finding_count, notes_text
        )
        .expect("write");
    }

    if !report.grouped_findings.is_empty() {
        writeln!(out).expect("write");
        writeln!(out, "### Findings").expect("write");
        let shown = report.grouped_findings.len().min(max_findings_inline);
        for (idx, group) in report.grouped_findings.iter().take(shown).enumerate() {
            render_grouped_finding(&mut out, idx + 1, group);
        }
        if report.grouped_findings.len() > shown {
            writeln!(out).expect("write");
            writeln!(
                out,
                "> Showing {shown} of {} grouped findings ({} raw). Inspect the JSON report (`simit.ci-report.v1`) for the complete list.",
                report.grouped_findings.len(),
                report.raw_findings.len()
            )
            .expect("write");
        }
    }

    out
}

fn render_grouped_finding(out: &mut String, ordinal: usize, group: &GroupedFinding) {
    let f = &group.primary;
    let diag_tag = match group.diagnosis_status {
        DiagnosisStatus::Confirmed => "confirmed",
        DiagnosisStatus::Suspected => "suspected",
        DiagnosisStatus::Unknown => "unknown",
    };
    let action_tag = match f.suggested_action.kind {
        ActionKind::Deterministic => "deterministic",
        ActionKind::Heuristic => "heuristic",
        ActionKind::Investigate => "investigate",
    };
    writeln!(out).expect("write");
    write!(out, "#### {ordinal}. `[{}]` {}", f.category, f.subject).expect("write");
    if let Some(id) = &f.id {
        write!(out, " (`{id}`)").expect("write");
    }
    if group.occurrence_count > 1 {
        write!(out, " — {} occurrences", group.occurrence_count).expect("write");
    }
    writeln!(out).expect("write");
    writeln!(out, "- **What Broke:** {}", f.what_broke).expect("write");
    if let Some(loc) = &f.location {
        let mut pos = loc.path.clone();
        if let Some(line) = loc.line {
            let _ = write!(pos, ":{line}");
            if let Some(col) = loc.column {
                let _ = write!(pos, ":{col}");
            }
        }
        writeln!(out, "- **Location:** `{pos}`").expect("write");
    }
    writeln!(
        out,
        "- **Diagnosis (`{diag_tag}`):** {}",
        f.diagnosis.summary
    )
    .expect("write");
    if !f.diagnosis.provenance.is_empty() {
        writeln!(
            out,
            "- **Provenance:** {}",
            f.diagnosis
                .provenance
                .iter()
                .map(|p| format!("`{p}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
        .expect("write");
    }
    write!(
        out,
        "- **Suggested Action (`{action_tag}`):** {}",
        f.suggested_action.summary
    )
    .expect("write");
    if let Some(cmd) = &f.suggested_action.command {
        write!(out, " (`{cmd}`)").expect("write");
    }
    writeln!(out).expect("write");
    if group.occurrence_count > 1 {
        let checks: Vec<&str> = group
            .occurrences
            .iter()
            .map(|o| o.check_id.as_str())
            .collect();
        writeln!(
            out,
            "- **Observed In (exact duplicate):** {}",
            checks.join(", ")
        )
        .expect("write");
    }
    if !group.confirmed_blocked_by.is_empty() {
        writeln!(
            out,
            "- **Blocked By (confirmed):** {}",
            group.confirmed_blocked_by.join(", ")
        )
        .expect("write");
    }
    if !group.blocks_checks.is_empty() {
        writeln!(
            out,
            "- **Blocks Checks (confirmed):** {}",
            group.blocks_checks.join(", ")
        )
        .expect("write");
    }
    if !group.suspected_related_fingerprints.is_empty() {
        writeln!(
            out,
            "- **Suspected Related (not merged):** {}",
            group
                .suspected_related_fingerprints
                .iter()
                .map(|fp| format!("`{fp}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
        .expect("write");
    }
    if !f.raw_evidence.excerpt.trim().is_empty() {
        writeln!(
            out,
            "- **Raw Evidence:** `{}`",
            single_line_excerpt(&f.raw_evidence.excerpt)
        )
        .expect("write");
    }
}

fn render_fallback_markdown(manifest: &Path, error: &anyhow::Error) -> String {
    format!(
        "## Single-Pass CI Qualification: INCOMPLETE (FAIL-CLOSED)\n\n\
         - **Reporter Preflight Failure:** Could not load or validate `{}`.\n\
         - **Error:** `{error:#}`\n\
         - **Gate Exit Code:** `2`\n\
         - **Suggested Action (`investigate`):** Inspect the CI setup/manifest generation step before re-running qualification.\n",
        manifest.display()
    )
}

fn parse_native_jobs(path: &Path, max_bytes: u64) -> Result<Vec<NativeJobOutcome>> {
    let raw = read_bounded_utf8(path, max_bytes)
        .with_context(|| format!("reading native jobs {}", path.display()))?;
    let value: Value = serde_json::from_str(&raw)
        .with_context(|| format!("decoding native jobs {}", path.display()))?;
    if value.is_array() {
        let jobs: Vec<NativeJobOutcome> = serde_json::from_value(value)
            .with_context(|| format!("parsing NativeJobOutcome[] from {}", path.display()))?;
        return Ok(jobs);
    }
    // Also accept GitHub Actions `${{ toJSON(needs) }}` map directly.
    if let Some(map) = value.as_object() {
        let mut jobs = Vec::with_capacity(map.len());
        for (lane, entry) in map {
            let result = entry
                .get("result")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let status = match result {
                "success" => NativeJobStatus::Passed,
                "failure" => NativeJobStatus::Failed,
                "cancelled" => NativeJobStatus::Cancelled,
                "skipped" => NativeJobStatus::Skipped,
                "timed_out" => NativeJobStatus::TimedOut,
                _ => NativeJobStatus::Unknown,
            };
            let artifact_uploaded = entry
                .get("outputs")
                .and_then(|o| o.get("artifact_uploaded"))
                .and_then(Value::as_str)
                != Some("false");
            jobs.push(NativeJobOutcome {
                lane: lane.clone(),
                status,
                artifact_uploaded,
            });
        }
        return Ok(jobs);
    }
    bail!(
        "native jobs file {} must be a JSON array or GitHub `needs` object",
        path.display()
    )
}

fn scan_contract_files(
    dir: &Path,
    base: &Path,
    suffix: &str,
    max_file_bytes: u64,
    seen: &mut BTreeSet<PathBuf>,
    emit: &mut impl FnMut(String, String),
) -> Result<()> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("reading directory {}", dir.display()))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort();
    for path in entries {
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            scan_contract_files(&path, base, suffix, max_file_bytes, seen, emit)?;
        } else if meta.is_file()
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.ends_with(suffix))
        {
            let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if seen.insert(canon) {
                let rel = path
                    .strip_prefix(base)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                let raw_json = read_bounded_utf8(&path, max_file_bytes)
                    .unwrap_or_else(|err| format!("{{\"__read_error__\": {:?}}}", err.to_string()));
                emit(rel, raw_json);
            }
        }
    }
    Ok(())
}

pub(crate) fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Result<String> {
    let file = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut buffer = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buffer)
        .with_context(|| format!("reading {}", path.display()))?;
    ensure!(
        (buffer.len() as u64) <= max_bytes,
        "file {} exceeds maximum allowed size ({max_bytes} bytes)",
        path.display()
    );
    String::from_utf8(buffer).with_context(|| format!("{} is not valid UTF-8", path.display()))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    std::io::Write::write_all(&mut temp, bytes)?;
    temp.persist(path)
        .map_err(|err| err.error)
        .with_context(|| format!("atomically writing {}", path.display()))?;
    Ok(())
}

fn append_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("opening {} for append", path.display()))?;
    std::io::Write::write_all(&mut file, bytes)?;
    Ok(())
}

fn build_preflight_fallback_report(manifest: &Path, error: &anyhow::Error) -> ReconciledReport {
    use super::report_contract::{
        Diagnosis, Evidence, Finding, REPORT_SCHEMA, RunIdentity, Severity, SuggestedAction,
    };
    ReconciledReport {
        schema: REPORT_SCHEMA.to_owned(),
        run: RunIdentity {
            revision: "0000000000000000000000000000000000000000".to_owned(),
            base_revision: None,
            run_id: "preflight-failure".to_owned(),
            attempt: 0,
            event: "unknown".to_owned(),
            profile: "unknown".to_owned(),
        },
        verdict: QualificationVerdict::Incomplete,
        gate_exit_code: QualificationVerdict::Incomplete.gate_exit_code(),
        accounting: Vec::new(),
        raw_findings: vec![Finding {
            id: None,
            check_id: "ci-report/preflight".to_owned(),
            fingerprint: "ci/reporting:preflight-failure".to_owned(),
            category: "ci/reporting".to_owned(),
            rule: Some("preflight-failure".to_owned()),
            severity: Severity::Error,
            subject: manifest.display().to_string(),
            location: None,
            what_broke: format!("CI reporter preflight failed closed: {error:#}"),
            raw_evidence: Evidence {
                excerpt: format!("{error:#}"),
                log_ref: None,
                exit_code: Some(QualificationVerdict::Incomplete.gate_exit_code()),
                sqlstate: None,
            },
            diagnosis: Diagnosis {
                status: DiagnosisStatus::Confirmed,
                summary: "The independent CI reporter could not load or validate the run manifest."
                    .to_owned(),
                provenance: vec![format!("manifest={}", manifest.display())],
            },
            suggested_action: SuggestedAction {
                kind: ActionKind::Investigate,
                summary: "Verify the expected-check manifest exists and conforms to `simit.ci-manifest.v1`."
                    .to_owned(),
                command: None,
            },
            blocked_by: Vec::new(),
            related_fingerprints: Vec::new(),
            attribution: None,
        }],
        grouped_findings: Vec::new(),
    }
}

fn format_disposition(disposition: Disposition) -> &'static str {
    match disposition {
        Disposition::Passed => "passed",
        Disposition::Failed => "failed",
        Disposition::Blocked => "blocked",
        Disposition::Cancelled => "cancelled",
        Disposition::TimedOut => "timed_out",
        Disposition::InfrastructureError => "infrastructure_error",
        Disposition::NotApplicable => "not_applicable",
    }
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", (ms as f64) / 1000.0)
    }
}

fn escape_table_cell(value: &str) -> String {
    value.replace('|', "\\|").replace('\n', " ")
}

fn single_line_excerpt(excerpt: &str) -> String {
    let compact: String = excerpt
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" / ");
    let compact = compact.replace('`', "'");
    if compact.len() <= 240 {
        compact
    } else {
        let mut end = 240;
        while !compact.is_char_boundary(end) && end > 0 {
            end -= 1;
        }
        format!("{}...", &compact[..end])
    }
}
