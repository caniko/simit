//! Adapters from existing upstream receipt formats into the canonical
//! `simit.ci-receipt.v1` and `simit.ci-findings.v1` interchange contract.
//!
//! Deliberately JSON-only: `simit` does not link `harbor-xtask` or `harbor-db`
//! Rust crates.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::group::GroupReceipt;
use super::report_contract::{
    ActionKind, Diagnosis, DiagnosisStatus, Disposition, Evidence, ExecutionReceipt,
    ExpectedCheckManifest, FINDINGS_SCHEMA, Finding, FindingsDocument, ProducerInfo,
    RECEIPT_SCHEMA, RunIdentity, Severity, SuggestedAction,
};
use super::report_reconcile::{RawFindingsInput, RawReceiptInput};
use super::report_runner::read_bounded_utf8;

const MAX_TAIL_BYTES: usize = 2048;

/// Converted receipt + optional findings pair from an existing producer artifact.
#[derive(Clone, Debug)]
pub struct AdaptedRecords {
    pub receipts: Vec<RawReceiptInput>,
    pub findings: Vec<RawFindingsInput>,
}

/// Convert an existing `simit.nix-group.v1` receipt into standard contract
/// receipts and findings.
///
/// Matches each group member's `installable` against manifest checks whose `id`
/// equals the installable directly or `nix/<sanitized-installable>`. If the
/// group receipt is incomplete (`complete == false`), only attempted members
/// receive receipts so unattempted manifest checks fail closed as missing.
pub fn adapt_nix_group_receipt(
    receipt_path: &Path,
    manifest: &ExpectedCheckManifest,
    max_file_bytes: u64,
) -> Result<AdaptedRecords> {
    let raw = read_bounded_utf8(receipt_path, max_file_bytes)
        .with_context(|| format!("reading nix-group receipt {}", receipt_path.display()))?;
    let group: GroupReceipt = serde_json::from_str(&raw)
        .with_context(|| format!("decoding nix-group receipt {}", receipt_path.display()))?;
    ensure!(
        group.schema == "simit.nix-group.v1",
        "unsupported nix-group receipt schema `{}`",
        group.schema
    );

    let group_dir = receipt_path.parent().unwrap_or_else(|| Path::new("."));
    let source_prefix = receipt_path.display().to_string();
    let mut receipts = Vec::new();
    let mut findings = Vec::new();

    for member in &group.results {
        let check_id = match_manifest_check_id(manifest, &member.installable, "nix")
            .unwrap_or_else(|| format!("nix/{}", sanitize_id_segment(&member.installable)));
        let hooks_ok = member
            .post_build_statuses
            .iter()
            .chain(&member.post_build_always_statuses)
            .all(|&code| code == 0);
        let fresh_ok = member.fresh_execution.unwrap_or(true);
        let passed = member.exit_status == 0 && member.output_map_valid && hooks_ok && fresh_ok;
        let disposition = if passed {
            Disposition::Passed
        } else {
            Disposition::Failed
        };

        let log_file = group_dir.join(&member.evidence).join("build.log");
        let log_ref = log_file
            .exists()
            .then(|| format!("{}/{}/build.log", group_dir.display(), member.evidence));
        let findings_rel = if passed {
            None
        } else {
            Some(format!(
                "adapted/nix-group/{}.findings.json",
                sanitize_id_segment(&check_id)
            ))
        };

        let receipt = ExecutionReceipt {
            schema: RECEIPT_SCHEMA.to_owned(),
            check_id: check_id.clone(),
            revision: group.head.clone(),
            run_id: group.run.clone(),
            attempt: group.attempt,
            disposition,
            exit_code: Some(member.exit_status),
            signal: None,
            duration_ms: 0,
            log_ref: log_ref.clone(),
            blocked_by: Vec::new(),
            not_applicable_rule: None,
            not_applicable_reason: None,
            findings_ref: findings_rel.clone(),
            producer: ProducerInfo {
                name: "simit-nix-group-adapter".to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                format: Some(group.schema.clone()),
            },
        };
        receipts.push(RawReceiptInput {
            source_path: format!("{source_prefix}#{}", member.evidence),
            expected_check_id: Some(check_id.clone()),
            raw_json: serde_json::to_string(&receipt)?,
        });

        if let Some(findings_path) = findings_rel {
            let excerpt = read_tail_bounded(&log_file, MAX_TAIL_BYTES).unwrap_or_else(|| {
                format!(
                    "installable={} exit_status={} output_map_valid={} post_build={:?} post_build_always={:?}",
                    member.installable,
                    member.exit_status,
                    member.output_map_valid,
                    member.post_build_statuses,
                    member.post_build_always_statuses
                )
            });
            let (diag_status, diag_summary, rule) = if member.exit_status == 0
                && !member.output_map_valid
            {
                (
                    DiagnosisStatus::Confirmed,
                    "Nix exited 0 but did not produce a valid derivation output map.".to_owned(),
                    "invalid-output-map",
                )
            } else if !hooks_ok {
                (
                    DiagnosisStatus::Confirmed,
                    "Post-build or diagnostic hook exited non-zero after Nix build.".to_owned(),
                    "post-build-hook-failed",
                )
            } else {
                (
                    DiagnosisStatus::Unknown,
                    "Nix build failed; inspect the captured build.log tail for the derivation error."
                        .to_owned(),
                    "nix-build-failed",
                )
            };
            let doc = FindingsDocument {
                schema: FINDINGS_SCHEMA.to_owned(),
                check_id: check_id.clone(),
                revision: group.head.clone(),
                run_id: group.run.clone(),
                attempt: group.attempt,
                producer: ProducerInfo {
                    name: "simit-nix-group-adapter".to_owned(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    format: Some(group.schema.clone()),
                },
                findings: vec![Finding {
                    id: None,
                    check_id,
                    fingerprint: format!("nix/build:{rule}:{}", member.installable),
                    category: "nix/build".to_owned(),
                    rule: Some(rule.to_owned()),
                    severity: Severity::Error,
                    subject: member.installable.clone(),
                    location: None,
                    what_broke: format!(
                        "Nix group member `{}` failed (exit_status={}, output_map_valid={}).",
                        member.installable, member.exit_status, member.output_map_valid
                    ),
                    raw_evidence: Evidence {
                        excerpt,
                        log_ref,
                        exit_code: Some(member.exit_status),
                        sqlstate: None,
                    },
                    diagnosis: Diagnosis {
                        status: diag_status,
                        summary: diag_summary,
                        provenance: vec![format!("nix-group:{source_prefix}#{}", member.evidence)],
                    },
                    suggested_action: SuggestedAction {
                        kind: ActionKind::Investigate,
                        summary: format!(
                            "Reproduce locally with `nix build --no-link -L {}` and inspect build.log.",
                            member.installable
                        ),
                        command: Some(format!("nix build --no-link -L {}", member.installable)),
                    },
                    blocked_by: Vec::new(),
                    related_fingerprints: Vec::new(),
                    attribution: None,
                }],
            };
            findings.push(RawFindingsInput {
                source_path: findings_path,
                raw_json: serde_json::to_string(&doc)?,
            });
        }
    }

    // Fail closed if the Nix group receipt did not explicitly finalize
    // (e.g. cancelled after saving the last member but before finalization),
    // while preserving all member diagnostics above.
    let all_members_passed = group.results.iter().all(|m| {
        let hooks_ok = m
            .post_build_statuses
            .iter()
            .chain(&m.post_build_always_statuses)
            .all(|&code| code == 0);
        m.exit_status == 0 && m.output_map_valid && hooks_ok && m.fresh_execution.unwrap_or(true)
    });
    if !group.complete
        || group.success.is_none()
        || (all_members_passed && group.success != Some(true))
    {
        receipts.push(RawReceiptInput {
            source_path: format!("{source_prefix}#group-incomplete"),
            expected_check_id: None,
            raw_json: format!(
                "{{\"__incomplete_nix_group__\":\"nix-group receipt did not finalize (complete={}, success={:?})\"}}",
                group.complete, group.success
            ),
        });
    }

    Ok(AdaptedRecords { receipts, findings })
}

#[derive(Deserialize)]
struct HarborCiReportWire {
    #[allow(dead_code, reason = "Present in harbor-xtask PipelineReport JSON")]
    success: bool,
    #[allow(dead_code, reason = "Present in harbor-xtask PipelineReport JSON")]
    elapsed_ms: u128,
    #[serde(default)]
    revision: Option<String>,
    #[serde(default)]
    run_id: Option<String>,
    #[serde(default)]
    attempt: Option<u64>,
    steps: Vec<HarborCiStepWire>,
}

#[derive(Deserialize)]
struct HarborCiStepWire {
    label: String,
    success: bool,
    elapsed_ms: u128,
    #[serde(default)]
    stdout: String,
    #[serde(default)]
    stderr: String,
}

/// Convert an existing `harbor-ci --report` (`harbor_xtask::PipelineReport`) JSON
/// into per-step receipts and findings. Run identity (`revision`, `run_id`,
/// `attempt`) is taken strictly from the artifact itself; legacy artifacts
/// without run-bound provenance cannot qualify as passed (fail-closed) while
/// still surfacing all captured step diagnostics.
pub fn adapt_harbor_ci_report(
    report_path: &Path,
    manifest: &ExpectedCheckManifest,
    _run: &RunIdentity,
    max_file_bytes: u64,
) -> Result<AdaptedRecords> {
    let raw = read_bounded_utf8(report_path, max_file_bytes)
        .with_context(|| format!("reading harbor-ci report {}", report_path.display()))?;
    let wire: HarborCiReportWire = serde_json::from_str(&raw)
        .with_context(|| format!("decoding harbor-ci report {}", report_path.display()))?;

    let revision = wire
        .revision
        .unwrap_or_else(|| "unverified-legacy-harbor-ci-report".to_owned());
    let run_id = wire
        .run_id
        .unwrap_or_else(|| "unverified-legacy".to_owned());
    let attempt = wire.attempt.unwrap_or(0);

    let source_prefix = report_path.display().to_string();
    let mut receipts = Vec::new();
    let mut findings = Vec::new();

    for (index, step) in wire.steps.iter().enumerate() {
        let check_id = match_manifest_check_id(manifest, &step.label, "harbor-ci")
            .unwrap_or_else(|| format!("harbor-ci/{}", sanitize_id_segment(&step.label)));
        let disposition = if step.success {
            Disposition::Passed
        } else {
            Disposition::Failed
        };
        let duration_ms = u64::try_from(step.elapsed_ms).unwrap_or(u64::MAX);
        let findings_rel = (!step.success).then(|| {
            format!(
                "adapted/harbor-ci/{}-{index}.findings.json",
                sanitize_id_segment(&check_id)
            )
        });

        let receipt = ExecutionReceipt {
            schema: RECEIPT_SCHEMA.to_owned(),
            check_id: check_id.clone(),
            revision: revision.clone(),
            run_id: run_id.clone(),
            attempt,
            disposition,
            exit_code: Some(i32::from(!step.success)),
            signal: None,
            duration_ms,
            log_ref: Some(source_prefix.clone()),
            blocked_by: Vec::new(),
            not_applicable_rule: None,
            not_applicable_reason: None,
            findings_ref: findings_rel.clone(),
            producer: ProducerInfo {
                name: "simit-harbor-ci-adapter".to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                format: Some("harbor-xtask.pipeline-report".to_owned()),
            },
        };
        receipts.push(RawReceiptInput {
            source_path: format!("{source_prefix}#step-{index}"),
            expected_check_id: Some(check_id.clone()),
            raw_json: serde_json::to_string(&receipt)?,
        });

        if let Some(findings_path) = findings_rel {
            let combined = if step.stderr.trim().is_empty() {
                step.stdout.as_str()
            } else {
                step.stderr.as_str()
            };
            let excerpt = tail_str(combined, MAX_TAIL_BYTES);
            let excerpt = if excerpt.trim().is_empty() {
                format!(
                    "step `{}` failed with no captured stdout/stderr (capture=false in harbor-xtask)",
                    step.label
                )
            } else {
                excerpt
            };
            let doc = FindingsDocument {
                schema: FINDINGS_SCHEMA.to_owned(),
                check_id: check_id.clone(),
                revision: revision.clone(),
                run_id: run_id.clone(),
                attempt,
                producer: ProducerInfo {
                    name: "simit-harbor-ci-adapter".to_owned(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    format: Some("harbor-xtask.pipeline-report".to_owned()),
                },
                findings: vec![Finding {
                    id: None,
                    check_id,
                    fingerprint: format!("rust/harbor-ci:step-failed:{}", sanitize_id_segment(&step.label)),
                    category: "rust/harbor-ci".to_owned(),
                    rule: Some("step-failed".to_owned()),
                    severity: Severity::Error,
                    subject: step.label.clone(),
                    location: None,
                    what_broke: format!(
                        "`harbor-ci` step `{}` failed after {duration_ms}ms.",
                        step.label
                    ),
                    raw_evidence: Evidence {
                        excerpt,
                        log_ref: Some(source_prefix.clone()),
                        exit_code: Some(1),
                        sqlstate: None,
                    },
                    diagnosis: Diagnosis {
                        status: DiagnosisStatus::Unknown,
                        summary: "Legacy harbor-ci PipelineReport lacks structured findings; raw output tail retained.".to_owned(),
                        provenance: vec![format!("harbor-ci:{source_prefix}#step-{index}")],
                    },
                    suggested_action: SuggestedAction {
                        kind: ActionKind::Investigate,
                        summary: format!(
                            "Inspect step `{}` output or upgrade harbor-ci to emit native `simit.ci-findings.v1`.",
                            step.label
                        ),
                        command: None,
                    },
                    blocked_by: Vec::new(),
                    related_fingerprints: Vec::new(),
                    attribution: None,
                }],
            };
            findings.push(RawFindingsInput {
                source_path: findings_path,
                raw_json: serde_json::to_string(&doc)?,
            });
        }
    }

    Ok(AdaptedRecords { receipts, findings })
}

#[derive(Deserialize)]
struct HarborDbRehearsalWire {
    schema: String,
    status: String,
    database: String,
    #[serde(default)]
    revision: Option<String>,
    #[serde(default)]
    run_id: Option<String>,
    #[serde(default)]
    attempt: Option<u64>,
    #[serde(default)]
    steps: Vec<HarborDbStepWire>,
    #[serde(default)]
    probes: Vec<HarborDbProbeWire>,
    #[serde(default)]
    failure: Option<String>,
    #[serde(default)]
    total_seconds: f64,
}

#[derive(Deserialize)]
struct HarborDbStepWire {
    name: String,
    expect_exit: i32,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    stderr_tail: String,
}

#[derive(Deserialize)]
struct HarborDbProbeWire {
    name: String,
    sql: String,
    #[serde(default)]
    error: Option<String>,
}

/// Convert an existing `harbor-db.rehearsal-receipt.v1` JSON into a standard
/// check receipt and per-step / per-probe findings (preserving *every* failed
/// probe, not just the first error recorded in `receipt.failure`).
pub fn adapt_harbor_db_rehearsal(
    receipt_path: &Path,
    check_id: &str,
    _run: &RunIdentity,
    max_file_bytes: u64,
) -> Result<AdaptedRecords> {
    let raw = read_bounded_utf8(receipt_path, max_file_bytes).with_context(|| {
        format!(
            "reading harbor-db rehearsal receipt {}",
            receipt_path.display()
        )
    })?;
    let wire: HarborDbRehearsalWire = serde_json::from_str(&raw).with_context(|| {
        format!(
            "decoding harbor-db rehearsal receipt {}",
            receipt_path.display()
        )
    })?;
    ensure!(
        wire.schema == "harbor-db.rehearsal-receipt.v1",
        "unsupported harbor-db rehearsal receipt schema `{}`",
        wire.schema
    );

    let revision = wire
        .revision
        .unwrap_or_else(|| "unverified-legacy-harbor-db-rehearsal".to_owned());
    let run_id = wire
        .run_id
        .unwrap_or_else(|| "unverified-legacy".to_owned());
    let attempt = wire.attempt.unwrap_or(0);

    let source_path = receipt_path.display().to_string();
    let passed = wire.status == "passed";
    let disposition = if passed {
        Disposition::Passed
    } else {
        Disposition::Failed
    };
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "Rehearsal durations are bounded non-negative seconds"
    )]
    let duration_ms = (wire.total_seconds.max(0.0) * 1000.0) as u64;

    let mut extracted_findings = Vec::new();
    for step in &wire.steps {
        let failed = step.error.is_some() || step.exit_code != Some(step.expect_exit);
        if failed {
            let excerpt = if step.stderr_tail.trim().is_empty() {
                step.error.clone().unwrap_or_else(|| {
                    format!(
                        "exit_code={:?} expected={}",
                        step.exit_code, step.expect_exit
                    )
                })
            } else {
                tail_str(&step.stderr_tail, MAX_TAIL_BYTES)
            };
            extracted_findings.push(Finding {
                id: None,
                check_id: check_id.to_owned(),
                fingerprint: format!(
                    "database/rehearsal:step:{}:{}",
                    wire.database,
                    sanitize_id_segment(&step.name)
                ),
                category: "database/rehearsal".to_owned(),
                rule: Some("rehearsal-step-failed".to_owned()),
                severity: Severity::Error,
                subject: format!("db:{}:step:{}", wire.database, step.name),
                location: None,
                what_broke: format!(
                    "Rehearsal step `{}` on database `{}` failed (exit_code={:?}, expected={}).",
                    step.name, wire.database, step.exit_code, step.expect_exit
                ),
                raw_evidence: Evidence {
                    excerpt,
                    log_ref: Some(source_path.clone()),
                    exit_code: step.exit_code,
                    sqlstate: None,
                },
                diagnosis: Diagnosis {
                    status: DiagnosisStatus::Unknown,
                    summary: step.error.clone().unwrap_or_else(|| {
                        "Rehearsal step exited with an unexpected code; inspect stderr_tail."
                            .to_owned()
                    }),
                    provenance: vec![format!("harbor-db-rehearsal:{source_path}#step:{}", step.name)],
                },
                suggested_action: SuggestedAction {
                    kind: ActionKind::Investigate,
                    summary: format!(
                        "Inspect step `{}` stderr_tail in the rehearsal receipt and replay against a disposable PG18 cluster.",
                        step.name
                    ),
                    command: None,
                },
                blocked_by: Vec::new(),
                related_fingerprints: Vec::new(),
                attribution: None,
            });
        }
    }

    for probe in &wire.probes {
        if let Some(error) = &probe.error {
            extracted_findings.push(Finding {
                id: None,
                check_id: check_id.to_owned(),
                fingerprint: format!(
                    "database/rehearsal:probe:{}:{}",
                    wire.database,
                    sanitize_id_segment(&probe.name)
                ),
                category: "database/rehearsal-probe".to_owned(),
                rule: Some("rehearsal-probe-failed".to_owned()),
                severity: Severity::Error,
                subject: format!("db:{}:probe:{}", wire.database, probe.name),
                location: None,
                what_broke: format!(
                    "Read-only rehearsal probe `{}` on database `{}` failed.",
                    probe.name, wire.database
                ),
                raw_evidence: Evidence {
                    excerpt: format!("sql={}; error={error}", probe.sql),
                    log_ref: Some(source_path.clone()),
                    exit_code: Some(1),
                    sqlstate: None,
                },
                diagnosis: Diagnosis {
                    status: DiagnosisStatus::Confirmed,
                    summary: format!(
                        "Read-only SQL probe `{}` returned an error on the rehearsed database.",
                        probe.name
                    ),
                    provenance: vec![format!(
                        "harbor-db-rehearsal:{source_path}#probe:{}",
                        probe.name
                    )],
                },
                suggested_action: SuggestedAction {
                    kind: ActionKind::Investigate,
                    summary: format!(
                        "Inspect probe `{}` query and schema state on the rehearsed database.",
                        probe.name
                    ),
                    command: None,
                },
                blocked_by: Vec::new(),
                related_fingerprints: Vec::new(),
                attribution: None,
            });
        }
    }

    if !passed && extracted_findings.is_empty() {
        let failure_msg = wire
            .failure
            .clone()
            .unwrap_or_else(|| "rehearsal failed before steps/probes ran".to_owned());
        extracted_findings.push(Finding {
            id: None,
            check_id: check_id.to_owned(),
            fingerprint: format!("database/rehearsal:setup:{}", wire.database),
            category: "database/rehearsal".to_owned(),
            rule: Some("rehearsal-failed".to_owned()),
            severity: Severity::Error,
            subject: format!("db:{}", wire.database),
            location: None,
            what_broke: format!(
                "Rehearsal on database `{}` failed: {failure_msg}",
                wire.database
            ),
            raw_evidence: Evidence {
                excerpt: failure_msg,
                log_ref: Some(source_path.clone()),
                exit_code: Some(1),
                sqlstate: None,
            },
            diagnosis: Diagnosis {
                status: DiagnosisStatus::Unknown,
                summary: "Rehearsal failed during dump/restore or cluster setup.".to_owned(),
                provenance: vec![format!("harbor-db-rehearsal:{source_path}")],
            },
            suggested_action: SuggestedAction {
                kind: ActionKind::Investigate,
                summary: "Inspect the rehearsal receipt failure field (e.g. missing grantee_roles or extension setup)."
                    .to_owned(),
                command: None,
            },
            blocked_by: Vec::new(),
            related_fingerprints: Vec::new(),
            attribution: None,
        });
    }

    let findings_rel = (!extracted_findings.is_empty()).then(|| {
        format!(
            "adapted/harbor-db/{}.findings.json",
            sanitize_id_segment(check_id)
        )
    });

    let receipt = ExecutionReceipt {
        schema: RECEIPT_SCHEMA.to_owned(),
        check_id: check_id.to_owned(),
        revision: revision.clone(),
        run_id: run_id.clone(),
        attempt,
        disposition,
        exit_code: Some(i32::from(!passed)),
        signal: None,
        duration_ms,
        log_ref: Some(source_path),
        blocked_by: Vec::new(),
        not_applicable_rule: None,
        not_applicable_reason: None,
        findings_ref: findings_rel.clone(),
        producer: ProducerInfo {
            name: "simit-harbor-db-adapter".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            format: Some(wire.schema),
        },
    };

    let mut findings = Vec::new();
    if let Some(findings_path) = findings_rel {
        let doc = FindingsDocument {
            schema: FINDINGS_SCHEMA.to_owned(),
            check_id: check_id.to_owned(),
            revision,
            run_id,
            attempt,
            producer: ProducerInfo {
                name: "simit-harbor-db-adapter".to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                format: Some("harbor-db.rehearsal-receipt.v1".to_owned()),
            },
            findings: extracted_findings,
        };
        findings.push(RawFindingsInput {
            source_path: findings_path,
            raw_json: serde_json::to_string(&doc)?,
        });
    }

    Ok(AdaptedRecords {
        receipts: vec![RawReceiptInput {
            source_path: format!(
                "adapted/harbor-db/{}.receipt.json",
                sanitize_id_segment(check_id)
            ),
            expected_check_id: Some(check_id.to_owned()),
            raw_json: serde_json::to_string(&receipt)?,
        }],
        findings,
    })
}

fn match_manifest_check_id(
    manifest: &ExpectedCheckManifest,
    raw_name: &str,
    prefix: &str,
) -> Option<String> {
    let sanitized = sanitize_id_segment(raw_name);
    let prefixed = format!("{prefix}/{sanitized}");
    manifest
        .checks
        .iter()
        .find(|c| c.id == raw_name || c.id == sanitized || c.id == prefixed)
        .map(|c| c.id.clone())
}

pub(crate) fn sanitize_id_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if matches!(lower, 'a'..='z' | '0'..='9' | '.' | '_' | '-') {
            out.push(lower);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches(['-', '.']);
    if trimmed.is_empty() {
        "check".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn read_tail_bounded(path: &Path, max_bytes: usize) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let max_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let start = len.saturating_sub(max_u64);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::with_capacity(usize::try_from(len - start).unwrap_or(max_bytes));
    file.take(max_u64).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).trim().to_owned())
}

fn tail_str(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.trim().to_owned();
    }
    let mut start = text.len() - max_bytes;
    while !text.is_char_boundary(start) && start < text.len() {
        start += 1;
    }
    text[start..].trim().to_owned()
}
