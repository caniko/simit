use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use simit::ci_runtime::report_contract::{
    ActionKind, Applicability, Attribution, AttributionStatus, Diagnosis, DiagnosisStatus,
    Disposition, Evidence, ExecutionProfile, ExecutionReceipt, ExpectedCheck,
    ExpectedCheckManifest, FINDINGS_SCHEMA, Finding, FindingsDocument, MANIFEST_SCHEMA,
    NativeJobOutcome, NativeJobStatus, ProducerInfo, QualificationVerdict, RECEIPT_SCHEMA,
    RunIdentity, Severity, SuggestedAction, contract_schema_json,
};
use simit::ci_runtime::report_reconcile::{
    RawFindingsInput, RawReceiptInput, ReconcileInput, reconcile,
};

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn fixture_dir(name: &str) -> PathBuf {
    workspace_root()
        .join("tests/fixtures/ci-contract")
        .join(name)
}

fn load_fixture(name: &str) -> ReconcileInput {
    let root = fixture_dir(name);
    let manifest_raw = fs::read_to_string(root.join("manifest.json")).expect("read manifest.json");
    let manifest: ExpectedCheckManifest =
        serde_json::from_str(&manifest_raw).expect("parse manifest.json");

    let mut receipts = Vec::new();
    collect_files(&root.join("receipts"), &root, &mut |rel, content| {
        receipts.push(RawReceiptInput {
            source_path: rel,
            expected_check_id: None,
            raw_json: content,
        });
    });

    let mut findings = Vec::new();
    collect_files(&root.join("findings"), &root, &mut |rel, content| {
        findings.push(RawFindingsInput {
            source_path: rel,
            raw_json: content,
        });
    });

    ReconcileInput {
        manifest,
        receipts,
        findings,
        native_jobs: Vec::new(),
    }
}

fn collect_files(dir: &Path, base: &Path, out: &mut impl FnMut(String, String)) {
    if !dir.exists() {
        return;
    }
    let mut entries: Vec<_> = fs::read_dir(dir)
        .expect("read_dir")
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_files(&path, base, out);
        } else {
            let rel = path
                .strip_prefix(base)
                .expect("strip prefix")
                .to_string_lossy()
                .replace('\\', "/");
            let content = fs::read_to_string(&path).expect("read fixture file");
            out(rel, content);
        }
    }
}

#[test]
fn checked_in_json_schemas_match_generated_contract() {
    let schema_dir = workspace_root().join("schemas");
    let update = std::env::var_os("SIMIT_UPDATE_SCHEMAS").is_some();
    for name in [
        "ci-manifest.v1",
        "ci-receipt.v1",
        "ci-findings.v1",
        "ci-report.v1",
    ] {
        let generated = contract_schema_json(name).expect("generate schema");
        let path = schema_dir.join(format!("{name}.schema.json"));
        if update {
            fs::create_dir_all(&schema_dir).expect("create schemas dir");
            fs::write(&path, &generated).expect("write schema");
        }
        let committed = fs::read_to_string(&path).unwrap_or_else(|err| {
            panic!(
                "missing schema {} ({err}); run with SIMIT_UPDATE_SCHEMAS=1 to generate",
                path.display()
            )
        });
        assert_eq!(
            committed,
            generated,
            "schema {} drifted from Rust contract types",
            path.display()
        );
    }
}

#[test]
fn golden_pass_fixture_passes_with_complete_accounting_and_advisory_visibility() {
    let input = load_fixture("pass");
    let report = reconcile(&input).expect("reconcile pass fixture");

    assert_eq!(report.verdict, QualificationVerdict::Passed);
    assert_eq!(report.gate_exit_code, 0);
    assert_eq!(report.accounting.len(), 5);

    let darwin = report
        .accounting
        .iter()
        .find(|row| row.check_id == "nix/darwin-build")
        .expect("darwin row");
    assert_eq!(darwin.disposition, Disposition::NotApplicable);
    assert!(!darwin.manifest_applicable);
    assert_eq!(
        darwin.not_applicable_rule.as_deref(),
        Some("platform-filter:linux-only-project")
    );

    // Advisory failure is still fully accounted for and visible in findings.
    let perf = report
        .accounting
        .iter()
        .find(|row| row.check_id == "e2e/perf-smoke")
        .expect("perf row");
    assert!(!perf.required);
    assert_eq!(perf.disposition, Disposition::Failed);
    assert_eq!(perf.finding_count, 1);
    assert_eq!(report.raw_findings.len(), 1);
    assert_eq!(report.raw_findings[0].id.as_deref(), Some("PERF-001"));
    assert_eq!(
        report.raw_findings[0].diagnosis.status,
        DiagnosisStatus::Unknown
    );
}

#[test]
fn golden_multi_fault_fixture_detects_all_defects_and_applies_conservative_grouping() {
    let input = load_fixture("multi-fault");
    let report = reconcile(&input).expect("reconcile multi-fault fixture");

    // Two required checks are blocked -> Incomplete (exit 2), never green.
    assert_eq!(report.verdict, QualificationVerdict::Incomplete);
    assert_eq!(report.gate_exit_code, 2);
    assert_eq!(report.accounting.len(), 8);

    // Every injected defect ID must be present in raw_findings.
    let detected_ids: BTreeSet<&str> = report
        .raw_findings
        .iter()
        .filter_map(|f| f.id.as_deref())
        .collect();
    let expected_ids: BTreeSet<&str> = [
        "DEFECT-CLIPPY",
        "DEFECT-COMPILE",
        "DEFECT-NIX-1",
        "DEFECT-NIX-2",
        "DEFECT-DB-IMMUT",
        "DEFECT-DB-UPGRADE",
        "DEFECT-DB-GRANT",
    ]
    .into_iter()
    .collect();
    assert_eq!(detected_ids, expected_ids);

    // Level 1 grouping: exact duplicate `DEFECT-COMPILE` appears twice in raw_findings
    // and collapses to one GroupedFinding with occurrence_count == 2.
    let compile_raw_count = report
        .raw_findings
        .iter()
        .filter(|f| f.id.as_deref() == Some("DEFECT-COMPILE"))
        .count();
    assert_eq!(compile_raw_count, 2);
    let compile_group = report
        .grouped_findings
        .iter()
        .find(|g| g.fingerprint == "compile/rustc:E0308:src/lib.rs:18")
        .expect("compile group");
    assert_eq!(compile_group.occurrence_count, 2);
    assert_eq!(compile_group.occurrences.len(), 2);

    // Level 2 grouping: confirmed `blocked_by` attaches blocked checks to their prerequisite.
    let upgrade_group = report
        .grouped_findings
        .iter()
        .find(|g| g.fingerprint == "database/upgrade:23502:migrations/0258_feature_kind.sql")
        .expect("upgrade group");
    assert_eq!(upgrade_group.blocks_checks, vec!["harbor-db/schema-parity"]);

    // Level 3 grouping: suspected related links symmetrically without merging distinct groups.
    let grant_group = report
        .grouped_findings
        .iter()
        .find(|g| g.fingerprint == "database/grants:public.pack_grant_audit:raven_runtime:DELETE")
        .expect("grant group");
    assert_eq!(
        grant_group.suspected_related_fingerprints,
        vec!["database/upgrade:23502:migrations/0258_feature_kind.sql"]
    );
    assert_eq!(
        upgrade_group.suspected_related_fingerprints,
        vec!["database/grants:public.pack_grant_audit:raven_runtime:DELETE"]
    );

    // When blocked checks are non-required, verdict is Failed (exit 1) because all
    // required checks completed with valid evidence and failed.
    let mut non_blocked_required = input;
    for check in &mut non_blocked_required.manifest.checks {
        if matches!(
            check.id.as_str(),
            "rust/unit-tests" | "harbor-db/schema-parity"
        ) {
            check.required = false;
        }
    }
    let failed_report = reconcile(&non_blocked_required).expect("reconcile failed");
    assert_eq!(failed_report.verdict, QualificationVerdict::Failed);
    assert_eq!(failed_report.gate_exit_code, 1);
}

#[test]
fn fail_closed_missing_receipt_prevents_green_gate_and_preserves_other_diagnostics() {
    let mut input = load_fixture("pass");
    input
        .receipts
        .retain(|r| !r.source_path.contains("rust-unit-tests"));

    let report = reconcile(&input).expect("reconcile");
    assert_eq!(report.verdict, QualificationVerdict::Incomplete);
    assert_eq!(report.gate_exit_code, 2);

    let unit = report
        .accounting
        .iter()
        .find(|r| r.check_id == "rust/unit-tests")
        .expect("unit row");
    assert!(!unit.receipt_valid);
    assert_eq!(unit.disposition, Disposition::InfrastructureError);
    assert!(
        report.raw_findings.iter().any(
            |f| f.rule.as_deref() == Some("missing-receipt") && f.check_id == "rust/unit-tests"
        )
    );
    // Advisory finding from another check is preserved.
    assert!(
        report
            .raw_findings
            .iter()
            .any(|f| f.id.as_deref() == Some("PERF-001"))
    );
}

#[test]
fn fail_closed_malformed_json_prevents_green_gate_and_preserves_other_checks() {
    let mut input = load_fixture("pass");
    for receipt in &mut input.receipts {
        if receipt.source_path.contains("rust-fmt") {
            receipt.raw_json = "{not-valid-json".to_owned();
        }
    }

    let report = reconcile(&input).expect("reconcile");
    assert_eq!(report.verdict, QualificationVerdict::Incomplete);
    assert_eq!(report.gate_exit_code, 2);
    assert!(
        report
            .raw_findings
            .iter()
            .any(|f| f.rule.as_deref() == Some("malformed-receipt") && f.check_id == "rust/fmt")
    );
    // Sibling checks still accounted as passed.
    let db = report
        .accounting
        .iter()
        .find(|r| r.check_id == "harbor-db/pg18-fresh")
        .expect("db row");
    assert_eq!(db.disposition, Disposition::Passed);
}

#[test]
fn fail_closed_unsupported_schema_version_prevents_green_gate() {
    let mut input = load_fixture("pass");
    for receipt in &mut input.receipts {
        if receipt.source_path.contains("harbor-db") {
            receipt.raw_json = receipt
                .raw_json
                .replace("simit.ci-receipt.v1", "simit.ci-receipt.v99");
        }
    }

    let report = reconcile(&input).expect("reconcile");
    assert_eq!(report.verdict, QualificationVerdict::Incomplete);
    assert_eq!(report.gate_exit_code, 2);
    assert!(report.raw_findings.iter().any(|f| {
        f.rule.as_deref() == Some("unsupported-schema") && f.check_id == "harbor-db/pg18-fresh"
    }));
}

#[test]
fn fail_closed_wrong_revision_and_stale_attempt_prevent_green_gate() {
    let mut wrong_rev = load_fixture("pass");
    for receipt in &mut wrong_rev.receipts {
        if receipt.source_path.contains("rust-fmt") {
            receipt.raw_json = receipt.raw_json.replace(
                "dc7c34ce11112222333344445555666677778888",
                "0000000000000000000000000000000000000000",
            );
        }
    }
    let rev_report = reconcile(&wrong_rev).expect("reconcile wrong rev");
    assert_eq!(rev_report.verdict, QualificationVerdict::Incomplete);
    assert!(
        rev_report.raw_findings.iter().any(|f| {
            f.rule.as_deref() == Some("revision-mismatch") && f.check_id == "rust/fmt"
        })
    );

    let mut stale_attempt = load_fixture("pass");
    for receipt in &mut stale_attempt.receipts {
        if receipt.source_path.contains("rust-unit-tests") {
            receipt.raw_json = receipt.raw_json.replace("\"attempt\": 1", "\"attempt\": 2");
        }
    }
    let attempt_report = reconcile(&stale_attempt).expect("reconcile stale attempt");
    assert_eq!(attempt_report.verdict, QualificationVerdict::Incomplete);
    assert!(attempt_report.raw_findings.iter().any(|f| {
        f.rule.as_deref() == Some("run-attempt-mismatch") && f.check_id == "rust/unit-tests"
    }));
}

#[test]
fn fail_closed_nonzero_exit_with_zero_findings_emits_unknown_fallback_finding() {
    let mut input = load_fixture("pass");
    for receipt in &mut input.receipts {
        if receipt.source_path.contains("rust-unit-tests") {
            receipt.raw_json = receipt
                .raw_json
                .replace("\"disposition\": \"passed\"", "\"disposition\": \"failed\"")
                .replace("\"exit_code\": 0", "\"exit_code\": 101");
        }
    }

    let report = reconcile(&input).expect("reconcile");
    assert_eq!(report.verdict, QualificationVerdict::Failed);
    assert_eq!(report.gate_exit_code, 1);

    let fallback = report
        .raw_findings
        .iter()
        .find(|f| f.rule.as_deref() == Some("nonzero-exit-no-findings"))
        .expect("fallback finding");
    assert_eq!(fallback.check_id, "rust/unit-tests");
    assert_eq!(fallback.diagnosis.status, DiagnosisStatus::Unknown);
    assert_eq!(fallback.suggested_action.kind, ActionKind::Investigate);
}

#[test]
fn fail_closed_cancelled_timed_out_and_artifact_upload_failure_prevent_green_gate() {
    // 1. Cancelled + timed-out missing receipts mapped from native CI job outcomes.
    let mut cancelled_input = load_fixture("pass");
    cancelled_input.receipts.retain(|r| {
        !r.source_path.contains("rust-unit-tests") && !r.source_path.contains("harbor-db")
    });
    cancelled_input.native_jobs = vec![
        NativeJobOutcome {
            lane: "unit-tests".to_owned(),
            status: NativeJobStatus::Cancelled,
            artifact_uploaded: true,
        },
        NativeJobOutcome {
            lane: "harbor-db".to_owned(),
            status: NativeJobStatus::TimedOut,
            artifact_uploaded: true,
        },
    ];
    let report = reconcile(&cancelled_input).expect("reconcile cancelled/timed out");
    assert_eq!(report.verdict, QualificationVerdict::Incomplete);
    assert_eq!(report.gate_exit_code, 2);
    assert_eq!(
        report
            .accounting
            .iter()
            .find(|r| r.check_id == "rust/unit-tests")
            .unwrap()
            .disposition,
        Disposition::Cancelled
    );
    assert_eq!(
        report
            .accounting
            .iter()
            .find(|r| r.check_id == "harbor-db/pg18-fresh")
            .unwrap()
            .disposition,
        Disposition::TimedOut
    );

    // 2. Artifact upload failure even when receipt somehow appears.
    let mut upload_failed = load_fixture("pass");
    upload_failed.native_jobs = vec![NativeJobOutcome {
        lane: "format-lint".to_owned(),
        status: NativeJobStatus::Passed,
        artifact_uploaded: false,
    }];
    let upload_report = reconcile(&upload_failed).expect("reconcile upload fail");
    assert_eq!(upload_report.verdict, QualificationVerdict::Incomplete);
    assert!(upload_report.raw_findings.iter().any(|f| {
        f.rule.as_deref() == Some("artifact-upload-failed") && f.check_id == "rust/fmt"
    }));
}

#[test]
fn fail_closed_unexplained_not_applicable_and_native_contradiction_prevent_green_gate() {
    // Producer cannot self-exempt a check that manifest marked applicable.
    let mut self_exempt = load_fixture("pass");
    for receipt in &mut self_exempt.receipts {
        if receipt.source_path.contains("harbor-db") {
            let mut value: serde_json::Value =
                serde_json::from_str(&receipt.raw_json).expect("json");
            value["disposition"] = serde_json::json!("not_applicable");
            value["not_applicable_rule"] = serde_json::json!("producer-self-skip");
            value["not_applicable_reason"] = serde_json::json!("skipped locally");
            receipt.raw_json = serde_json::to_string_pretty(&value).expect("serialize");
        }
    }
    let skip_report = reconcile(&self_exempt).expect("reconcile self-exempt");
    assert_eq!(skip_report.verdict, QualificationVerdict::Incomplete);
    assert!(skip_report.raw_findings.iter().any(|f| {
        f.rule.as_deref() == Some("unexplained-not-applicable")
            && f.check_id == "harbor-db/pg18-fresh"
    }));

    // Native job failure contradicts a passing receipt.
    let mut contradicted = load_fixture("pass");
    contradicted.native_jobs = vec![NativeJobOutcome {
        lane: "unit-tests".to_owned(),
        status: NativeJobStatus::Failed,
        artifact_uploaded: true,
    }];
    let contra_report = reconcile(&contradicted).expect("reconcile contradiction");
    assert_eq!(contra_report.verdict, QualificationVerdict::Incomplete);
    assert!(contra_report.raw_findings.iter().any(|f| {
        f.rule.as_deref() == Some("native-job-contradiction") && f.check_id == "rust/unit-tests"
    }));
}

#[test]
fn fail_closed_duplicate_receipts_prevent_green_gate() {
    let mut input = load_fixture("pass");
    let dup = input
        .receipts
        .iter()
        .find(|r| r.source_path.contains("rust-fmt"))
        .expect("rust-fmt")
        .clone();
    input.receipts.push(RawReceiptInput {
        source_path: "receipts/format-lint/rust-fmt/duplicate.receipt.json".to_owned(),
        expected_check_id: None,
        raw_json: dup.raw_json,
    });

    let report = reconcile(&input).expect("reconcile duplicate");
    assert_eq!(report.verdict, QualificationVerdict::Incomplete);
    assert!(
        report.raw_findings.iter().any(|f| {
            f.rule.as_deref() == Some("duplicate-receipt") && f.check_id == "rust/fmt"
        })
    );
}

#[test]
fn contract_validation_enforces_invariants_strictly() {
    let valid_run = RunIdentity {
        revision: "dc7c34ce11112222333344445555666677778888".to_owned(),
        base_revision: None,
        run_id: "run-1".to_owned(),
        attempt: 1,
        event: "pull_request".to_owned(),
        profile: "pr-default".to_owned(),
    };
    let profile = ExecutionProfile {
        runtime: "cargo".to_owned(),
        runner: "ubuntu-24.04".to_owned(),
        timeout_seconds: 300,
        max_jobs: Some(2),
        cores: Some(2),
        retry_budget: 0,
    };

    // Cyclic prerequisites rejected.
    let cyclic = ExpectedCheckManifest {
        schema: MANIFEST_SCHEMA.to_owned(),
        run: valid_run.clone(),
        checks: vec![
            ExpectedCheck {
                id: "a".to_owned(),
                lane: "l".to_owned(),
                required: true,
                applicability: Applicability::Applicable,
                prerequisites: vec!["b".to_owned()],
                execution_profile: profile.clone(),
                receipt_path: "receipts/a.json".to_owned(),
            },
            ExpectedCheck {
                id: "b".to_owned(),
                lane: "l".to_owned(),
                required: true,
                applicability: Applicability::Applicable,
                prerequisites: vec!["a".to_owned()],
                execution_profile: profile,
                receipt_path: "receipts/b.json".to_owned(),
            },
        ],
    };
    assert!(cyclic.validate().is_err());

    // Blocked receipt without blocked_by rejected.
    let bad_blocked = ExecutionReceipt {
        schema: RECEIPT_SCHEMA.to_owned(),
        check_id: "a".to_owned(),
        revision: valid_run.revision.clone(),
        run_id: "run-1".to_owned(),
        attempt: 1,
        disposition: Disposition::Blocked,
        exit_code: None,
        signal: None,
        duration_ms: 0,
        log_ref: None,
        blocked_by: Vec::new(),
        not_applicable_rule: None,
        not_applicable_reason: None,
        findings_ref: None,
        producer: ProducerInfo {
            name: "simit".to_owned(),
            version: "0.21.0".to_owned(),
            format: None,
        },
    };
    assert!(bad_blocked.validate().is_err());

    // Deterministic suggested action with suspected diagnosis rejected.
    let bad_finding_doc = FindingsDocument {
        schema: FINDINGS_SCHEMA.to_owned(),
        check_id: "a".to_owned(),
        revision: valid_run.revision,
        run_id: "run-1".to_owned(),
        attempt: 1,
        producer: ProducerInfo {
            name: "simit".to_owned(),
            version: "0.21.0".to_owned(),
            format: None,
        },
        findings: vec![Finding {
            id: None,
            check_id: "a".to_owned(),
            fingerprint: "fp".to_owned(),
            category: "database/grants".to_owned(),
            rule: None,
            severity: Severity::Error,
            subject: "public.t".to_owned(),
            location: None,
            what_broke: "grant drifted".to_owned(),
            raw_evidence: Evidence {
                excerpt: "priv=DELETE".to_owned(),
                log_ref: None,
                exit_code: Some(1),
                sqlstate: None,
            },
            diagnosis: Diagnosis {
                status: DiagnosisStatus::Suspected,
                summary: "maybe migration X".to_owned(),
                provenance: Vec::new(),
            },
            suggested_action: SuggestedAction {
                kind: ActionKind::Deterministic,
                summary: "REVOKE DELETE".to_owned(),
                command: None,
            },
            blocked_by: Vec::new(),
            related_fingerprints: Vec::new(),
            attribution: Some(Attribution {
                status: AttributionStatus::New,
                base_revision: None,
                comparison_profile: None,
                baseline_ref: None,
            }),
        }],
    };
    assert!(bad_finding_doc.validate().is_err());

    // Unknown fields rejected by serde(deny_unknown_fields) (e.g. producer trying to set `required`).
    let rogue_required_receipt = r#"{
      "schema": "simit.ci-receipt.v1",
      "check_id": "a",
      "revision": "dc7c34ce11112222333344445555666677778888",
      "run_id": "run-1",
      "attempt": 1,
      "disposition": "passed",
      "required": false,
      "duration_ms": 1,
      "producer": { "name": "simit", "version": "0.21.0" }
    }"#;
    assert!(serde_json::from_str::<ExecutionReceipt>(rogue_required_receipt).is_err());
}

#[test]
fn fail_closed_transitive_prerequisite_chain_through_advisory_check() {
    let run = RunIdentity {
        revision: "dc7c34ce11112222333344445555666677778888".to_owned(),
        base_revision: None,
        run_id: "run-transitive-1".to_owned(),
        attempt: 1,
        event: "pull_request".to_owned(),
        profile: "pr-default".to_owned(),
    };
    let exec_profile = ExecutionProfile {
        runtime: "cargo".to_owned(),
        runner: "ubuntu-24.04".to_owned(),
        timeout_seconds: 600,
        max_jobs: None,
        cores: None,
        retry_budget: 0,
    };
    let make_receipt = |check_id: &str, disposition: Disposition, exit_code: i32| {
        serde_json::to_string(&ExecutionReceipt {
            schema: RECEIPT_SCHEMA.to_owned(),
            check_id: check_id.to_owned(),
            revision: run.revision.clone(),
            run_id: run.run_id.clone(),
            attempt: run.attempt,
            disposition,
            exit_code: Some(exit_code),
            signal: None,
            duration_ms: 10,
            log_ref: None,
            blocked_by: Vec::new(),
            not_applicable_rule: None,
            not_applicable_reason: None,
            findings_ref: None,
            producer: ProducerInfo {
                name: "simit".to_owned(),
                version: "0.21.0".to_owned(),
                format: None,
            },
        })
        .expect("serialize receipt")
    };

    // Intentionally declare dependent C before intermediate advisory B and root advisory A
    // so topological ordering (not manifest declaration order) must drive propagation.
    let manifest = ExpectedCheckManifest {
        schema: MANIFEST_SCHEMA.to_owned(),
        run: run.clone(),
        checks: vec![
            ExpectedCheck {
                id: "check/c-required".to_owned(),
                lane: "lane-c".to_owned(),
                required: true,
                applicability: Applicability::Applicable,
                prerequisites: vec!["check/b-advisory".to_owned()],
                execution_profile: exec_profile.clone(),
                receipt_path: "receipts/c.json".to_owned(),
            },
            ExpectedCheck {
                id: "check/b-advisory".to_owned(),
                lane: "lane-b".to_owned(),
                required: false,
                applicability: Applicability::Applicable,
                prerequisites: vec!["check/a-advisory".to_owned()],
                execution_profile: exec_profile.clone(),
                receipt_path: "receipts/b.json".to_owned(),
            },
            ExpectedCheck {
                id: "check/a-advisory".to_owned(),
                lane: "lane-a".to_owned(),
                required: false,
                applicability: Applicability::Applicable,
                prerequisites: Vec::new(),
                execution_profile: exec_profile.clone(),
                receipt_path: "receipts/a.json".to_owned(),
            },
        ],
    };

    let report = reconcile(&ReconcileInput {
        manifest,
        receipts: vec![
            RawReceiptInput {
                source_path: "receipts/a.json".to_owned(),
                expected_check_id: Some("check/a-advisory".to_owned()),
                raw_json: make_receipt("check/a-advisory", Disposition::Failed, 1),
            },
            RawReceiptInput {
                source_path: "receipts/b.json".to_owned(),
                expected_check_id: Some("check/b-advisory".to_owned()),
                raw_json: make_receipt("check/b-advisory", Disposition::Passed, 0),
            },
            RawReceiptInput {
                source_path: "receipts/c.json".to_owned(),
                expected_check_id: Some("check/c-required".to_owned()),
                raw_json: make_receipt("check/c-required", Disposition::Passed, 0),
            },
        ],
        findings: Vec::new(),
        native_jobs: Vec::new(),
    })
    .expect("reconcile transitive chain");

    assert_eq!(report.verdict, QualificationVerdict::Incomplete);
    assert_eq!(report.gate_exit_code, 2);

    let b_row = report
        .accounting
        .iter()
        .find(|row| row.check_id == "check/b-advisory")
        .expect("b row");
    assert!(!b_row.receipt_valid);
    assert!(report.raw_findings.iter().any(|f| {
        f.check_id == "check/b-advisory" && f.rule.as_deref() == Some("unsatisfied-prerequisite")
    }));

    let c_row = report
        .accounting
        .iter()
        .find(|row| row.check_id == "check/c-required")
        .expect("c row");
    assert!(!c_row.receipt_valid);
    assert!(report.raw_findings.iter().any(|f| {
        f.check_id == "check/c-required" && f.rule.as_deref() == Some("unsatisfied-prerequisite")
    }));

    // Verify that an advisory-only chain without a required dependent still flags B's
    // accounting without failing the overall required gate.
    let advisory_only_manifest = ExpectedCheckManifest {
        schema: MANIFEST_SCHEMA.to_owned(),
        run: run.clone(),
        checks: vec![
            ExpectedCheck {
                id: "check/r-unrelated".to_owned(),
                lane: "lane-r".to_owned(),
                required: true,
                applicability: Applicability::Applicable,
                prerequisites: Vec::new(),
                execution_profile: exec_profile.clone(),
                receipt_path: "receipts/r.json".to_owned(),
            },
            ExpectedCheck {
                id: "check/b-advisory".to_owned(),
                lane: "lane-b".to_owned(),
                required: false,
                applicability: Applicability::Applicable,
                prerequisites: vec!["check/a-advisory".to_owned()],
                execution_profile: exec_profile.clone(),
                receipt_path: "receipts/b.json".to_owned(),
            },
            ExpectedCheck {
                id: "check/a-advisory".to_owned(),
                lane: "lane-a".to_owned(),
                required: false,
                applicability: Applicability::Applicable,
                prerequisites: Vec::new(),
                execution_profile: exec_profile,
                receipt_path: "receipts/a.json".to_owned(),
            },
        ],
    };
    let advisory_report = reconcile(&ReconcileInput {
        manifest: advisory_only_manifest,
        receipts: vec![
            RawReceiptInput {
                source_path: "receipts/r.json".to_owned(),
                expected_check_id: Some("check/r-unrelated".to_owned()),
                raw_json: make_receipt("check/r-unrelated", Disposition::Passed, 0),
            },
            RawReceiptInput {
                source_path: "receipts/a.json".to_owned(),
                expected_check_id: Some("check/a-advisory".to_owned()),
                raw_json: make_receipt("check/a-advisory", Disposition::Failed, 1),
            },
            RawReceiptInput {
                source_path: "receipts/b.json".to_owned(),
                expected_check_id: Some("check/b-advisory".to_owned()),
                raw_json: make_receipt("check/b-advisory", Disposition::Passed, 0),
            },
        ],
        findings: Vec::new(),
        native_jobs: Vec::new(),
    })
    .expect("reconcile advisory-only chain");

    assert_eq!(advisory_report.verdict, QualificationVerdict::Passed);
    assert_eq!(advisory_report.gate_exit_code, 0);
    assert!(
        !advisory_report
            .accounting
            .iter()
            .find(|row| row.check_id == "check/b-advisory")
            .expect("b row")
            .receipt_valid
    );
}
