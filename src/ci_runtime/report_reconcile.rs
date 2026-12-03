//! Fail-closed reconciliation of Expected-Check Manifest, Execution Receipts,
//! Findings Documents, and Native CI Job Outcomes.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde_json::Value;

use super::report_contract::{
    ActionKind, Applicability, CheckAccounting, Diagnosis, DiagnosisStatus, Disposition, Evidence,
    ExecutionReceipt, ExpectedCheck, ExpectedCheckManifest, FINDINGS_SCHEMA, Finding,
    FindingsDocument, GroupedFinding, NativeJobOutcome, NativeJobStatus, OccurrenceRef,
    QualificationVerdict, RECEIPT_SCHEMA, REPORT_SCHEMA, ReconciledReport, RunIdentity, Severity,
    SuggestedAction,
};

/// Raw receipt file payload supplied to reconciliation.
#[derive(Clone, Debug)]
pub struct RawReceiptInput {
    /// Relative path where the receipt was discovered (for provenance).
    pub source_path: String,
    /// Optional manifest `check_id` inferred from the expected `receipt_path`.
    pub expected_check_id: Option<String>,
    /// Raw JSON bytes/text of the receipt file.
    pub raw_json: String,
}

/// Raw findings file payload supplied to reconciliation.
#[derive(Clone, Debug)]
pub struct RawFindingsInput {
    /// Relative path where the findings file was discovered.
    pub source_path: String,
    /// Raw JSON bytes/text of the findings file.
    pub raw_json: String,
}

/// Complete inputs to [`reconcile`].
#[derive(Clone, Debug)]
pub struct ReconcileInput {
    pub manifest: ExpectedCheckManifest,
    pub receipts: Vec<RawReceiptInput>,
    pub findings: Vec<RawFindingsInput>,
    pub native_jobs: Vec<NativeJobOutcome>,
}

/// Reconcile manifest, receipts, findings, and native CI job outcomes under
/// fail-closed rules.
pub fn reconcile(input: &ReconcileInput) -> Result<ReconciledReport> {
    input.manifest.validate()?;

    let manifest = &input.manifest;
    let manifest_ids: BTreeSet<&str> = manifest.checks.iter().map(|c| c.id.as_str()).collect();
    let path_to_check: BTreeMap<&str, &str> = manifest
        .checks
        .iter()
        .map(|c| (c.receipt_path.as_str(), c.id.as_str()))
        .collect();
    let mut native_by_lane: BTreeMap<&str, &NativeJobOutcome> = BTreeMap::new();
    let mut duplicate_native_lanes: BTreeSet<&str> = BTreeSet::new();
    for job in &input.native_jobs {
        if let Some(prev) = native_by_lane.insert(job.lane.as_str(), job) {
            duplicate_native_lanes.insert(job.lane.as_str());
            // Keep the more severe / non-passing outcome conservatively.
            if prev.status != NativeJobStatus::Passed || !prev.artifact_uploaded {
                native_by_lane.insert(job.lane.as_str(), prev);
            }
        }
    }

    let mut parsed_receipts: BTreeMap<String, Vec<(String, ExecutionReceipt)>> = BTreeMap::new();
    let mut receipt_errors_by_check: BTreeMap<String, Vec<Finding>> = BTreeMap::new();
    let mut unmanifested_findings: Vec<Finding> = Vec::new();

    for raw in &input.receipts {
        let inferred_check_id = raw
            .expected_check_id
            .as_deref()
            .or_else(|| path_to_check.get(raw.source_path.as_str()).copied())
            .map(str::to_owned);

        match parse_receipt_checked(&raw.raw_json, &raw.source_path) {
            Ok(receipt) => {
                if !manifest_ids.contains(receipt.check_id.as_str()) {
                    unmanifested_findings.push(reporting_finding(
                        &receipt.check_id,
                        "unmanifested-receipt",
                        Severity::Warning,
                        format!("Unmanifested receipt emitted for `{}`", receipt.check_id),
                        format!(
                            "Receipt at `{}` declares check_id `{}` which is not in the expected-check manifest.",
                            raw.source_path, receipt.check_id
                        ),
                        "Check ID is absent from the run's expected-check manifest and cannot fulfill any declared check.",
                        vec![format!("source_path={}", raw.source_path)],
                        ActionKind::Investigate,
                        "Declare the check in the expected-check manifest or remove the stale producer.",
                    ));
                    continue;
                }
                parsed_receipts
                    .entry(receipt.check_id.clone())
                    .or_default()
                    .push((raw.source_path.clone(), receipt));
            }
            Err((rule, detail)) => {
                let target_check = inferred_check_id
                    .or_else(|| extract_string_field(&raw.raw_json, "check_id"))
                    .unwrap_or_else(|| "ci-report/unknown-receipt".to_owned());
                let finding = reporting_finding(
                    &target_check,
                    rule,
                    Severity::Error,
                    format!("Invalid receipt at `{}`", raw.source_path),
                    detail,
                    format!(
                        "Receipt `{}` failed contract validation ({rule}); fail-closed reporting rejects unreadable or unsupported evidence.",
                        raw.source_path
                    ),
                    vec![format!("source_path={}", raw.source_path)],
                    ActionKind::Investigate,
                    "Inspect the producer step log and ensure it writes valid `simit.ci-receipt.v1` JSON atomically.",
                );
                receipt_errors_by_check
                    .entry(target_check)
                    .or_default()
                    .push(finding);
            }
        }
    }

    let mut findings_by_path: BTreeMap<&str, &RawFindingsInput> = BTreeMap::new();
    let mut findings_by_check: BTreeMap<String, Vec<Finding>> = BTreeMap::new();
    let mut findings_errors_by_check: BTreeMap<String, Vec<Finding>> = BTreeMap::new();

    for raw in &input.findings {
        findings_by_path.insert(raw.source_path.as_str(), raw);
        match parse_findings_checked(&raw.raw_json, &raw.source_path, &manifest.run) {
            Ok(doc) => {
                findings_by_check
                    .entry(doc.check_id)
                    .or_default()
                    .extend(doc.findings);
            }
            Err((rule, target_check, detail)) => {
                let check_id =
                    target_check.unwrap_or_else(|| "ci-report/unknown-findings".to_owned());
                let finding = reporting_finding(
                    &check_id,
                    rule,
                    Severity::Error,
                    format!("Invalid findings document at `{}`", raw.source_path),
                    detail,
                    format!(
                        "Findings document `{}` failed contract validation ({rule}); fail-closed reporting rejects malformed or mismatched diagnostics.",
                        raw.source_path
                    ),
                    vec![format!("source_path={}", raw.source_path)],
                    ActionKind::Investigate,
                    "Inspect the diagnostic producer and verify schema version, revision/run/attempt binding, and JSON validity.",
                );
                findings_errors_by_check
                    .entry(check_id)
                    .or_default()
                    .push(finding);
            }
        }
    }

    let mut accounting = Vec::with_capacity(manifest.checks.len());
    let mut raw_findings = Vec::new();
    let mut required_failed = false;
    let mut required_incomplete = false;

    for check in &manifest.checks {
        let native = native_by_lane.get(check.lane.as_str()).copied();
        let mut check_findings = Vec::new();
        let mut recon_errors = Vec::new();

        if let Some(errs) = receipt_errors_by_check.remove(&check.id) {
            for err in errs {
                recon_errors.push(err.what_broke.clone());
                check_findings.push(err);
            }
        }
        if let Some(errs) = findings_errors_by_check.remove(&check.id) {
            for err in errs {
                recon_errors.push(err.what_broke.clone());
                check_findings.push(err);
            }
        }

        // Pull any valid findings associated with this check.
        if let Some(valid_findings) = findings_by_check.remove(&check.id) {
            check_findings.extend(valid_findings);
        }

        let mut check_row = reconcile_one_check(
            check,
            &manifest.run,
            parsed_receipts.remove(&check.id),
            native,
            &findings_by_path,
            &mut check_findings,
            &mut recon_errors,
        );

        // Update required verdict flags strictly from accounting (never from grouping).
        if check.required && check.applicability.is_applicable() {
            if !check_row.receipt_valid || !check_row.reconciliation_errors.is_empty() {
                required_incomplete = true;
            } else {
                match check_row.disposition {
                    Disposition::Passed => {}
                    Disposition::Failed => required_failed = true,
                    Disposition::Blocked
                    | Disposition::Cancelled
                    | Disposition::TimedOut
                    | Disposition::InfrastructureError
                    | Disposition::NotApplicable => {
                        required_incomplete = true;
                    }
                }
            }
        }

        check_row.finding_count = check_findings.len();
        raw_findings.extend(check_findings);
        accounting.push(check_row);
    }

    // Validate manifest-declared prerequisites transitively in topological order
    // across all applicable checks (both advisory and required). An intermediate
    // advisory check whose prerequisite did not validly pass is invalidated first,
    // which then propagates to any downstream required dependent.
    let index_by_id: BTreeMap<&str, usize> = manifest
        .checks
        .iter()
        .enumerate()
        .map(|(idx, check)| (check.id.as_str(), idx))
        .collect();
    for idx in topological_check_order(&manifest.checks, &index_by_id) {
        let check = &manifest.checks[idx];
        if !check.applicability.is_applicable() {
            continue;
        }
        if accounting[idx].disposition != Disposition::Passed || !accounting[idx].receipt_valid {
            continue;
        }
        let mut bad_prereqs = Vec::new();
        for prereq_id in &check.prerequisites {
            let ok = index_by_id.get(prereq_id.as_str()).is_some_and(|&p_idx| {
                let row = &accounting[p_idx];
                !row.manifest_applicable
                    || (row.disposition == Disposition::Passed
                        && row.receipt_valid
                        && row.reconciliation_errors.is_empty())
            });
            if !ok {
                bad_prereqs.push(prereq_id.clone());
            }
        }
        if !bad_prereqs.is_empty() {
            let msg = format!(
                "Check `{}` claimed passed while declared prerequisite(s) were not validly passed: {:?}",
                check.id, bad_prereqs
            );
            accounting[idx].receipt_valid = false;
            accounting[idx].reconciliation_errors.push(msg.clone());
            accounting[idx].finding_count += 1;
            raw_findings.push(reporting_finding(
                &check.id,
                "unsatisfied-prerequisite",
                Severity::Error,
                msg,
                format!(
                    "prerequisites={:?} unsatisfied={bad_prereqs:?}",
                    check.prerequisites
                ),
                "A dependent check cannot qualify as passed when a declared prerequisite failed, was missing, or had invalid evidence.",
                bad_prereqs
                    .iter()
                    .map(|p| format!("prerequisite={p}"))
                    .collect(),
                ActionKind::Investigate,
                "Verify prerequisite execution receipts and ensure dependents are blocked when a prerequisite does not pass.",
            ));
            if check.required {
                required_incomplete = true;
            }
        }
    }

    // Reject duplicate native-job outcomes for the same lane (fail-closed).
    for lane in duplicate_native_lanes {
        required_incomplete = true;
        raw_findings.push(reporting_finding(
            &format!("ci-report/native-lane/{lane}"),
            "duplicate-native-job",
            Severity::Error,
            format!("Duplicate native CI job outcomes supplied for lane `{lane}`"),
            format!("lane={lane} appeared more than once in native_jobs input"),
            "Conflicting or duplicate native job entries make lane status ambiguous; fail-closed reporting rejects duplicate lane records.",
            vec![format!("lane={lane}")],
            ActionKind::Investigate,
            "Ensure each CI lane appears at most once in the native-jobs input.",
        ));
    }

    // Preserve any stray parse/validation errors and valid findings for checks
    // outside the manifest without allowing them to fulfill declared checks.
    for (_, errs) in receipt_errors_by_check {
        required_incomplete = true;
        raw_findings.extend(errs);
    }
    for (_, errs) in findings_errors_by_check {
        required_incomplete = true;
        raw_findings.extend(errs);
    }
    for (_, extra) in findings_by_check {
        raw_findings.extend(extra);
    }
    raw_findings.extend(unmanifested_findings);

    let verdict = if required_incomplete {
        QualificationVerdict::Incomplete
    } else if required_failed {
        QualificationVerdict::Failed
    } else {
        QualificationVerdict::Passed
    };

    let grouped_findings = build_grouped_findings(&raw_findings, &accounting);

    Ok(ReconciledReport {
        schema: REPORT_SCHEMA.to_owned(),
        run: manifest.run.clone(),
        verdict,
        gate_exit_code: verdict.gate_exit_code(),
        accounting,
        raw_findings,
        grouped_findings,
    })
}

fn reconcile_one_check(
    check: &ExpectedCheck,
    run: &RunIdentity,
    receipts: Option<Vec<(String, ExecutionReceipt)>>,
    native: Option<&NativeJobOutcome>,
    findings_by_path: &BTreeMap<&str, &RawFindingsInput>,
    check_findings: &mut Vec<Finding>,
    recon_errors: &mut Vec<String>,
) -> CheckAccounting {
    let manifest_applicable = check.applicability.is_applicable();

    if let Applicability::NotApplicable { rule, reason } = &check.applicability {
        return CheckAccounting {
            check_id: check.id.clone(),
            lane: check.lane.clone(),
            required: check.required,
            manifest_applicable: false,
            disposition: Disposition::NotApplicable,
            receipt_valid: true,
            native_job_status: native.map(|n| n.status),
            exit_code: None,
            duration_ms: None,
            blocked_by: Vec::new(),
            not_applicable_rule: Some(rule.clone()),
            not_applicable_reason: Some(reason.clone()),
            finding_count: 0,
            reconciliation_errors: std::mem::take(recon_errors),
        };
    }

    // Check artifact upload failure from native CI outcome first.
    let artifact_failed = native.is_some_and(|n| !n.artifact_uploaded);
    if artifact_failed {
        let msg = format!(
            "Artifact upload failed for lane `{}` covering check `{}`",
            check.lane, check.id
        );
        recon_errors.push(msg.clone());
        check_findings.push(reporting_finding(
            &check.id,
            "artifact-upload-failed",
            Severity::Error,
            msg,
            format!(
                "Native CI lane `{}` reported artifact_uploaded=false.",
                check.lane
            ),
            "Evidence artifacts could not be handed off to the independent reporter; fail-closed gate refuses partial handoff.",
            vec![format!("lane={}", check.lane), "artifact_uploaded=false".to_owned()],
            ActionKind::Investigate,
            "Check runner disk space, upload permissions, and artifact retention logs for this lane.",
        ));
    }

    let Some(mut entries) = receipts else {
        // No valid receipt arrived. Determine disposition from native outcome if available.
        let disposition = match native.map(|n| n.status) {
            Some(NativeJobStatus::Cancelled) => Disposition::Cancelled,
            Some(NativeJobStatus::TimedOut) => Disposition::TimedOut,
            _ => Disposition::InfrastructureError,
        };
        if recon_errors.is_empty() {
            let rule = match disposition {
                Disposition::Cancelled => "cancelled-missing-receipt",
                Disposition::TimedOut => "timed-out-missing-receipt",
                _ => "missing-receipt",
            };
            let msg = format!(
                "Missing execution receipt for applicable check `{}` (expected `{}`)",
                check.id, check.receipt_path
            );
            recon_errors.push(msg.clone());
            check_findings.push(reporting_finding(
                &check.id,
                rule,
                Severity::Error,
                msg,
                format!(
                    "Expected receipt `{}` not found; native lane `{}` status={:?}.",
                    check.receipt_path,
                    check.lane,
                    native.map(|n| n.status)
                ),
                match disposition {
                    Disposition::Cancelled => "Lane was cancelled before emitting a terminal execution receipt.".to_owned(),
                    Disposition::TimedOut => "Lane timed out before emitting a terminal execution receipt.".to_owned(),
                    _ => "Applicable check did not produce a valid execution receipt.".to_owned(),
                },
                vec![
                    format!("expected_receipt_path={}", check.receipt_path),
                    format!("lane={}", check.lane),
                ],
                ActionKind::Investigate,
                "Inspect the lane log to see why the runner exited before writing its receipt atomically.",
            ));
        }
        return CheckAccounting {
            check_id: check.id.clone(),
            lane: check.lane.clone(),
            required: check.required,
            manifest_applicable,
            disposition,
            receipt_valid: false,
            native_job_status: native.map(|n| n.status),
            exit_code: None,
            duration_ms: None,
            blocked_by: Vec::new(),
            not_applicable_rule: None,
            not_applicable_reason: None,
            finding_count: 0,
            reconciliation_errors: std::mem::take(recon_errors),
        };
    };

    if entries.len() > 1 {
        let paths: Vec<&str> = entries.iter().map(|(p, _)| p.as_str()).collect();
        let msg = format!(
            "Duplicate execution receipts for check `{}`: {}",
            check.id,
            paths.join(", ")
        );
        recon_errors.push(msg.clone());
        check_findings.push(reporting_finding(
            &check.id,
            "duplicate-receipt",
            Severity::Error,
            msg,
            format!("Found {} receipts for check `{}`.", entries.len(), check.id),
            "Multiple receipts claimed the same check_id in one attempt, indicating path clobbering or retry collision.",
            paths.iter().map(|p| format!("source_path={p}")).collect(),
            ActionKind::Investigate,
            "Ensure every check instance writes to a unique manifest-assigned receipt_path.",
        ));
        return CheckAccounting {
            check_id: check.id.clone(),
            lane: check.lane.clone(),
            required: check.required,
            manifest_applicable,
            disposition: Disposition::InfrastructureError,
            receipt_valid: false,
            native_job_status: native.map(|n| n.status),
            exit_code: None,
            duration_ms: None,
            blocked_by: Vec::new(),
            not_applicable_rule: None,
            not_applicable_reason: None,
            finding_count: 0,
            reconciliation_errors: std::mem::take(recon_errors),
        };
    }

    let (source_path, receipt) = entries.remove(0);
    let mut receipt_valid = !artifact_failed && recon_errors.is_empty();

    // Verify exact revision / run / attempt binding.
    if receipt.revision != run.revision {
        receipt_valid = false;
        let msg = format!(
            "Receipt `{source_path}` revision `{}` does not match tested revision `{}`",
            receipt.revision, run.revision
        );
        recon_errors.push(msg.clone());
        check_findings.push(reporting_finding(
            &check.id,
            "revision-mismatch",
            Severity::Error,
            msg,
            format!("receipt.revision={} manifest.revision={}", receipt.revision, run.revision),
            "Stale or cross-commit artifact was supplied to the reporter; fail-closed gate rejects mismatched revisions.",
            vec![format!("source_path={source_path}")],
            ActionKind::Investigate,
            "Re-run the full pipeline on the exact target revision and verify checkout refs.",
        ));
    }
    if receipt.run_id != run.run_id || receipt.attempt != run.attempt {
        receipt_valid = false;
        let msg = format!(
            "Receipt `{source_path}` run/attempt `{}/{}` does not match `{}/{}`",
            receipt.run_id, receipt.attempt, run.run_id, run.attempt
        );
        recon_errors.push(msg.clone());
        check_findings.push(reporting_finding(
            &check.id,
            "run-attempt-mismatch",
            Severity::Error,
            msg,
            format!(
                "receipt={}/{} manifest={}/{}",
                receipt.run_id, receipt.attempt, run.run_id, run.attempt
            ),
            "Receipt belongs to a different run or retry attempt and cannot qualify this attempt.",
            vec![format!("source_path={source_path}")],
            ActionKind::Investigate,
            "Ensure artifact names include run_id and attempt, and trigger a full re-run rather than mixing stale attempt artifacts.",
        ));
    }

    // Producer may not unilaterally mark a manifest-applicable check `not_applicable`.
    if receipt.disposition == Disposition::NotApplicable {
        receipt_valid = false;
        let msg = format!(
            "Check `{}` declared applicable in manifest but receipt reported not_applicable",
            check.id
        );
        recon_errors.push(msg.clone());
        check_findings.push(reporting_finding(
            &check.id,
            "unexplained-not-applicable",
            Severity::Error,
            msg,
            format!(
                "manifest=applicable receipt.rule={:?} receipt.reason={:?}",
                receipt.not_applicable_rule, receipt.not_applicable_reason
            ),
            "Producers cannot self-exempt a check that the expected-check manifest marked applicable.",
            vec![format!("source_path={source_path}")],
            ActionKind::Investigate,
            "Either declare the applicability selection rule in the manifest or execute the check.",
        ));
    }

    // Verify referenced findings file exists when `findings_ref` is declared.
    if let Some(findings_ref) = &receipt.findings_ref
        && !findings_by_path.contains_key(findings_ref.as_str())
    {
        receipt_valid = false;
        let msg =
            format!("Receipt `{source_path}` references missing findings file `{findings_ref}`");
        recon_errors.push(msg.clone());
        check_findings.push(reporting_finding(
            &check.id,
            "missing-findings-file",
            Severity::Error,
            msg,
            format!("receipt.findings_ref={findings_ref} not present in supplied findings"),
            "Receipt declared a findings document that was not collected by the reporter.",
            vec![format!("source_path={source_path}")],
            ActionKind::Investigate,
            "Verify the findings path matches the artifact upload glob and is written atomically before the receipt.",
        ));
    }

    // Validate `blocked_by` references declared prerequisites.
    if receipt.disposition == Disposition::Blocked {
        let invalid_blockers: Vec<&String> = receipt
            .blocked_by
            .iter()
            .filter(|b| !check.prerequisites.contains(b))
            .collect();
        if !invalid_blockers.is_empty() {
            receipt_valid = false;
            let msg = format!(
                "Check `{}` reported undeclared blocked_by prerequisite(s): {:?}",
                check.id, invalid_blockers
            );
            recon_errors.push(msg.clone());
            check_findings.push(reporting_finding(
                &check.id,
                "undeclared-blocked-by",
                Severity::Error,
                msg,
                format!("blocked_by={:?} declared_prerequisites={:?}", receipt.blocked_by, check.prerequisites),
                "A check may only be blocked by prerequisites explicitly declared in the expected-check manifest.",
                vec![format!("source_path={source_path}")],
                ActionKind::Investigate,
                "Declare the genuine dependency in the manifest or remove the invalid block.",
            ));
        }
    }

    // Reconcile against native CI job status: any non-success native outcome
    // (including Failed, Cancelled, TimedOut, Skipped, or Unknown) contradicts
    // a passing receipt for an applicable check.
    if let Some(native_job) = native
        && receipt.disposition == Disposition::Passed
        && native_job.status != NativeJobStatus::Passed
    {
        receipt_valid = false;
        let msg = format!(
            "Receipt for `{}` claimed passed, but native CI lane `{}` reported {:?}",
            check.id, check.lane, native_job.status
        );
        recon_errors.push(msg.clone());
        check_findings.push(reporting_finding(
            &check.id,
            "native-job-contradiction",
            Severity::Error,
            msg,
            format!(
                "receipt.disposition=passed native_job.status={:?}",
                native_job.status
            ),
            "Native CI job outcome contradicts a passing receipt (e.g. post-step failure, OOM kill, or runner cancellation).",
            vec![format!("lane={}", check.lane), format!("source_path={source_path}")],
            ActionKind::Investigate,
            "Inspect the full native CI lane log for post-receipt crashes, OOM kills, or timeouts.",
        ));
    }

    // Enforce nonzero exit with zero parsed findings -> explicit fallback finding.
    let nonzero_exit = receipt.exit_code.is_some_and(|code| code != 0) || receipt.signal.is_some();
    let has_non_reporting_finding = check_findings.iter().any(|f| f.category != "ci/reporting");
    if (receipt.disposition == Disposition::Failed || nonzero_exit) && !has_non_reporting_finding {
        check_findings.push(Finding {
            id: None,
            check_id: check.id.clone(),
            fingerprint: format!("ci/unparsed:{}:exit={:?}", check.id, receipt.exit_code),
            category: "ci/unparsed-failure".to_owned(),
            rule: Some("nonzero-exit-no-findings".to_owned()),
            severity: Severity::Error,
            subject: check.id.clone(),
            location: None,
            what_broke: format!(
                "Check `{}` exited unsuccessfully (exit_code={:?}, signal={:?}) with zero structured findings",
                check.id, receipt.exit_code, receipt.signal
            ),
            raw_evidence: Evidence {
                excerpt: format!(
                    "disposition={:?} exit_code={:?} signal={:?} log_ref={:?}",
                    receipt.disposition, receipt.exit_code, receipt.signal, receipt.log_ref
                ),
                log_ref: receipt.log_ref.clone(),
                exit_code: receipt.exit_code,
                sqlstate: None,
            },
            diagnosis: Diagnosis {
                status: DiagnosisStatus::Unknown,
                summary: "Command failed without emitting any structured diagnostic findings."
                    .to_owned(),
                provenance: vec![format!("source_path={source_path}")],
            },
            suggested_action: SuggestedAction {
                kind: ActionKind::Investigate,
                summary: "Inspect the raw check log and add or repair the parser for this tool."
                    .to_owned(),
                command: receipt
                    .log_ref
                    .as_ref()
                    .map(|log| format!("inspect log: {log}")),
            },
            blocked_by: Vec::new(),
            related_fingerprints: Vec::new(),
            attribution: None,
        });
    }

    // Emit an explicit accounting finding for blocked/cancelled/timed_out/infra checks
    // when no finding was attached yet so they never vanish from the summary.
    if matches!(
        receipt.disposition,
        Disposition::Blocked
            | Disposition::Cancelled
            | Disposition::TimedOut
            | Disposition::InfrastructureError
    ) && check_findings.is_empty()
    {
        let (rule, what_broke, diagnosis_summary) = match receipt.disposition {
            Disposition::Blocked => (
                "blocked-check",
                format!(
                    "Check `{}` was blocked by prerequisite(s): {}",
                    check.id,
                    receipt.blocked_by.join(", ")
                ),
                "Execution was skipped because a declared prerequisite check did not produce valid inputs/state.".to_owned(),
            ),
            Disposition::Cancelled => (
                "cancelled-check",
                format!("Check `{}` was cancelled before completion", check.id),
                "Execution was cancelled; qualification is incomplete.".to_owned(),
            ),
            Disposition::TimedOut => (
                "timed-out-check",
                format!("Check `{}` exceeded its execution timeout", check.id),
                "Execution hit its wall-clock deadline; qualification is incomplete.".to_owned(),
            ),
            Disposition::InfrastructureError => (
                "infrastructure-error",
                format!("Check `{}` hit an infrastructure error", check.id),
                "Runner or environment failure prevented check execution; qualification is incomplete.".to_owned(),
            ),
            _ => unreachable!(),
        };
        check_findings.push(Finding {
            id: None,
            check_id: check.id.clone(),
            fingerprint: format!("ci/disposition:{rule}:{}", check.id),
            category: "ci/disposition".to_owned(),
            rule: Some(rule.to_owned()),
            severity: Severity::Error,
            subject: check.id.clone(),
            location: None,
            what_broke,
            raw_evidence: Evidence {
                excerpt: format!(
                    "disposition={:?} blocked_by={:?} log_ref={:?}",
                    receipt.disposition, receipt.blocked_by, receipt.log_ref
                ),
                log_ref: receipt.log_ref.clone(),
                exit_code: receipt.exit_code,
                sqlstate: None,
            },
            diagnosis: Diagnosis {
                status: DiagnosisStatus::Confirmed,
                summary: diagnosis_summary,
                provenance: vec![format!("source_path={source_path}")],
            },
            suggested_action: SuggestedAction {
                kind: ActionKind::Investigate,
                summary: if receipt.disposition == Disposition::Blocked {
                    format!(
                        "Fix prerequisite check(s) [{}] first, then re-run.",
                        receipt.blocked_by.join(", ")
                    )
                } else {
                    "Inspect runner logs and re-run once infrastructure or deadline issues are resolved.".to_owned()
                },
                command: None,
            },
            blocked_by: receipt.blocked_by.clone(),
            related_fingerprints: Vec::new(),
            attribution: None,
        });
    }

    let effective_disposition = if !receipt_valid && receipt.disposition == Disposition::Passed {
        Disposition::InfrastructureError
    } else {
        receipt.disposition
    };

    CheckAccounting {
        check_id: check.id.clone(),
        lane: check.lane.clone(),
        required: check.required,
        manifest_applicable,
        disposition: effective_disposition,
        receipt_valid,
        native_job_status: native.map(|n| n.status),
        exit_code: receipt.exit_code,
        duration_ms: Some(receipt.duration_ms),
        blocked_by: receipt.blocked_by,
        not_applicable_rule: receipt.not_applicable_rule,
        not_applicable_reason: receipt.not_applicable_reason,
        finding_count: 0,
        reconciliation_errors: std::mem::take(recon_errors),
    }
}

fn parse_receipt_checked(
    raw_json: &str,
    source_path: &str,
) -> std::result::Result<ExecutionReceipt, (&'static str, String)> {
    let value: Value = serde_json::from_str(raw_json).map_err(|err| {
        (
            "malformed-receipt",
            format!("{source_path}: invalid JSON: {err}"),
        )
    })?;
    if let Some(schema) = value.get("schema").and_then(Value::as_str)
        && schema != RECEIPT_SCHEMA
    {
        return Err((
            "unsupported-schema",
            format!(
                "{source_path}: unsupported receipt schema `{schema}` (expected `{RECEIPT_SCHEMA}`)"
            ),
        ));
    }
    let receipt: ExecutionReceipt = serde_json::from_value(value).map_err(|err| {
        (
            "malformed-receipt",
            format!("{source_path}: schema decode failed: {err}"),
        )
    })?;
    receipt.validate().map_err(|err| {
        (
            "malformed-receipt",
            format!("{source_path}: validation failed: {err}"),
        )
    })?;
    Ok(receipt)
}

fn parse_findings_checked(
    raw_json: &str,
    source_path: &str,
    run: &RunIdentity,
) -> std::result::Result<FindingsDocument, (&'static str, Option<String>, String)> {
    let value: Value = serde_json::from_str(raw_json).map_err(|err| {
        (
            "malformed-findings",
            None,
            format!("{source_path}: invalid JSON: {err}"),
        )
    })?;
    let inferred_check = value
        .get("check_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(schema) = value.get("schema").and_then(Value::as_str)
        && schema != FINDINGS_SCHEMA
    {
        return Err((
            "unsupported-schema",
            inferred_check,
            format!(
                "{source_path}: unsupported findings schema `{schema}` (expected `{FINDINGS_SCHEMA}`)"
            ),
        ));
    }
    let doc: FindingsDocument = serde_json::from_value(value).map_err(|err| {
        (
            "malformed-findings",
            inferred_check.clone(),
            format!("{source_path}: schema decode failed: {err}"),
        )
    })?;
    doc.validate().map_err(|err| {
        (
            "malformed-findings",
            Some(doc.check_id.clone()),
            format!("{source_path}: validation failed: {err}"),
        )
    })?;
    if doc.revision != run.revision {
        return Err((
            "revision-mismatch",
            Some(doc.check_id.clone()),
            format!(
                "{source_path}: findings revision `{}` does not match tested revision `{}`",
                doc.revision, run.revision
            ),
        ));
    }
    if doc.run_id != run.run_id || doc.attempt != run.attempt {
        return Err((
            "run-attempt-mismatch",
            Some(doc.check_id.clone()),
            format!(
                "{source_path}: findings run/attempt `{}/{}` does not match `{}/{}`",
                doc.run_id, doc.attempt, run.run_id, run.attempt
            ),
        ));
    }
    Ok(doc)
}

fn extract_string_field(raw_json: &str, field: &str) -> Option<String> {
    serde_json::from_str::<Value>(raw_json)
        .ok()?
        .get(field)?
        .as_str()
        .map(str::to_owned)
}

#[allow(
    clippy::too_many_arguments,
    reason = "Synthetic reporting findings carry explicit observation, diagnosis, provenance, and action fields"
)]
fn reporting_finding(
    check_id: &str,
    rule: &str,
    severity: Severity,
    what_broke: String,
    excerpt: String,
    diagnosis_summary: impl Into<String>,
    provenance: Vec<String>,
    action_kind: ActionKind,
    action_summary: impl Into<String>,
) -> Finding {
    Finding {
        id: None,
        check_id: check_id.to_owned(),
        fingerprint: format!("ci/reporting:{rule}:{check_id}"),
        category: "ci/reporting".to_owned(),
        rule: Some(rule.to_owned()),
        severity,
        subject: check_id.to_owned(),
        location: None,
        what_broke,
        raw_evidence: Evidence {
            excerpt,
            log_ref: None,
            exit_code: None,
            sqlstate: None,
        },
        diagnosis: Diagnosis {
            status: DiagnosisStatus::Confirmed,
            summary: diagnosis_summary.into(),
            provenance,
        },
        suggested_action: SuggestedAction {
            kind: action_kind,
            summary: action_summary.into(),
            command: None,
        },
        blocked_by: Vec::new(),
        related_fingerprints: Vec::new(),
        attribution: None,
    }
}

/// Conservative 3-level display grouping:
/// 1. Exact duplicate observations (`fingerprint`) merged in display while all
///    raw findings remain verbatim in `raw_findings`.
/// 2. Confirmed `blocked_by` relationships attached to their prerequisite(s).
/// 3. Suspected `related_fingerprints` linked without merging or claiming a
///    shared root cause.
fn build_grouped_findings(
    raw_findings: &[Finding],
    accounting: &[CheckAccounting],
) -> Vec<GroupedFinding> {
    let mut blocked_by_prereq: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for row in accounting {
        for prereq in &row.blocked_by {
            blocked_by_prereq
                .entry(prereq.as_str())
                .or_default()
                .insert(row.check_id.as_str());
        }
    }

    let mut index_by_fp: BTreeMap<String, usize> = BTreeMap::new();
    let mut groups: Vec<GroupedFinding> = Vec::new();

    for (raw_index, finding) in raw_findings.iter().enumerate() {
        let occurrence = OccurrenceRef {
            raw_index,
            check_id: finding.check_id.clone(),
            subject: finding.subject.clone(),
        };
        if let Some(&idx) = index_by_fp.get(&finding.fingerprint) {
            let group = &mut groups[idx];
            group.occurrence_count += 1;
            group.occurrences.push(occurrence);
            for blocker in &finding.blocked_by {
                if !group.confirmed_blocked_by.contains(blocker) {
                    group.confirmed_blocked_by.push(blocker.clone());
                }
            }
            for related in &finding.related_fingerprints {
                if related != &group.fingerprint
                    && !group.suspected_related_fingerprints.contains(related)
                {
                    group.suspected_related_fingerprints.push(related.clone());
                }
            }
        } else {
            let blocks_checks = blocked_by_prereq
                .get(finding.check_id.as_str())
                .map(|set| set.iter().map(|s| (*s).to_owned()).collect())
                .unwrap_or_default();
            let related: Vec<String> = finding
                .related_fingerprints
                .iter()
                .filter(|fp| *fp != &finding.fingerprint)
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let idx = groups.len();
            index_by_fp.insert(finding.fingerprint.clone(), idx);
            groups.push(GroupedFinding {
                fingerprint: finding.fingerprint.clone(),
                category: finding.category.clone(),
                severity: finding.severity,
                diagnosis_status: finding.diagnosis.status,
                primary: finding.clone(),
                occurrence_count: 1,
                occurrences: vec![occurrence],
                confirmed_blocked_by: finding.blocked_by.clone(),
                blocks_checks,
                suspected_related_fingerprints: related,
            });
        }
    }

    // Also make suspected related links symmetric across present groups without merging.
    let present: BTreeSet<String> = groups.iter().map(|g| g.fingerprint.clone()).collect();
    let mut reverse_links: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for group in &groups {
        for related in &group.suspected_related_fingerprints {
            if present.contains(related) {
                reverse_links
                    .entry(related.clone())
                    .or_default()
                    .insert(group.fingerprint.clone());
            }
        }
    }
    for group in &mut groups {
        if let Some(back) = reverse_links.get(&group.fingerprint) {
            let mut merged: BTreeSet<String> = group
                .suspected_related_fingerprints
                .iter()
                .cloned()
                .collect();
            merged.extend(back.iter().cloned());
            merged.remove(&group.fingerprint);
            group.suspected_related_fingerprints = merged.into_iter().collect();
        }
    }

    groups
}

/// Return manifest check indices in deterministic topological order (prerequisites
/// before dependents). `ExpectedCheckManifest::validate` guarantees acyclicity.
fn topological_check_order(
    checks: &[ExpectedCheck],
    index_by_id: &BTreeMap<&str, usize>,
) -> Vec<usize> {
    fn visit(
        idx: usize,
        checks: &[ExpectedCheck],
        index_by_id: &BTreeMap<&str, usize>,
        visited: &mut [bool],
        order: &mut Vec<usize>,
    ) {
        if visited[idx] {
            return;
        }
        visited[idx] = true;
        for prereq_id in &checks[idx].prerequisites {
            if let Some(&prereq_idx) = index_by_id.get(prereq_id.as_str()) {
                visit(prereq_idx, checks, index_by_id, visited, order);
            }
        }
        order.push(idx);
    }

    let mut visited = vec![false; checks.len()];
    let mut order = Vec::with_capacity(checks.len());
    for idx in 0..checks.len() {
        visit(idx, checks, index_by_id, &mut visited, &mut order);
    }
    order
}
