use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde_json::json;
use simit::ci_runtime::report_contract::{
    Disposition, QualificationVerdict, REPORT_SCHEMA, ReconciledReport,
};

fn simit_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_simit"))
}

fn fixture_dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/ci-contract")
        .join(name)
}

#[test]
fn cli_passes_golden_pass_fixture_without_workspace_or_git() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let json_out = scratch.path().join("out/report.json");
    let md_out = scratch.path().join("out/report.md");
    let summary_out = scratch.path().join("step-summary.md");
    let fixture = fixture_dir("pass");

    // Run in an empty directory (no Cargo.toml, no flake.nix, no .git) to prove independence.
    let output = Command::new(simit_bin())
        .current_dir(scratch.path())
        .env("GITHUB_STEP_SUMMARY", &summary_out)
        .args([
            "ci",
            "report",
            "--manifest",
            fixture.join("manifest.json").to_str().unwrap(),
            "--input-dir",
            fixture.to_str().unwrap(),
            "--json-out",
            json_out.to_str().unwrap(),
            "--markdown-out",
            md_out.to_str().unwrap(),
            "--github-step-summary",
        ])
        .output()
        .expect("run simit ci report");

    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let report: ReconciledReport =
        serde_json::from_str(&fs::read_to_string(&json_out).expect("read json"))
            .expect("decode report");
    assert_eq!(report.schema, REPORT_SCHEMA);
    assert_eq!(report.verdict, QualificationVerdict::Passed);
    assert_eq!(report.gate_exit_code, 0);

    let md = fs::read_to_string(&md_out).expect("read markdown");
    assert!(md.contains("Single-Pass CI Qualification: PASSED"));
    assert!(md.contains("nix/darwin-build"));
    assert!(md.contains("PERF-001"));
    assert!(md.contains("Diagnosis (`unknown`)"));
    assert_eq!(fs::read_to_string(&summary_out).expect("summary"), md);
}

#[test]
fn cli_reports_multi_fault_and_exits_2_on_blocked_required_checks() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let json_out = scratch.path().join("report.json");
    let md_out = scratch.path().join("report.md");
    let fixture = fixture_dir("multi-fault");

    let output = Command::new(simit_bin())
        .current_dir(scratch.path())
        .args([
            "ci",
            "report",
            "--manifest",
            fixture.join("manifest.json").to_str().unwrap(),
            "--input-dir",
            fixture.to_str().unwrap(),
            "--json-out",
            json_out.to_str().unwrap(),
            "--markdown-out",
            md_out.to_str().unwrap(),
        ])
        .output()
        .expect("run simit ci report");

    assert_eq!(output.status.code(), Some(2));
    let md = fs::read_to_string(&md_out).expect("read markdown");
    assert!(md.contains("INCOMPLETE (FAIL-CLOSED)"));
    for id in [
        "DEFECT-CLIPPY",
        "DEFECT-COMPILE",
        "DEFECT-NIX-1",
        "DEFECT-NIX-2",
        "DEFECT-DB-IMMUT",
        "DEFECT-DB-UPGRADE",
        "DEFECT-DB-GRANT",
    ] {
        assert!(md.contains(id), "missing {id} in Markdown:\n{md}");
    }
    assert!(md.contains("2 occurrences"));
    assert!(md.contains("Blocks Checks (confirmed):"));
    assert!(md.contains("Suspected Related (not merged):"));
}

#[test]
fn cli_writes_fallback_report_and_exits_2_on_missing_or_malformed_manifest() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let md_out = scratch.path().join("fallback.md");
    let missing_manifest = scratch.path().join("does-not-exist.json");

    let output = Command::new(simit_bin())
        .current_dir(scratch.path())
        .args([
            "ci",
            "report",
            "--manifest",
            missing_manifest.to_str().unwrap(),
            "--markdown-out",
            md_out.to_str().unwrap(),
        ])
        .output()
        .expect("run simit ci report");

    assert_eq!(output.status.code(), Some(2));
    let fallback = fs::read_to_string(&md_out).expect("read fallback markdown");
    assert!(fallback.contains("INCOMPLETE (FAIL-CLOSED)"));
    assert!(fallback.contains("Reporter Preflight Failure"));
}

#[test]
fn cli_parses_github_needs_json_and_fails_closed_on_upload_failure_or_cancel() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let json_out = scratch.path().join("report.json");
    let needs_path = scratch.path().join("needs.json");
    fs::write(
        &needs_path,
        serde_json::to_string_pretty(&json!({
            "format-lint": { "result": "success", "outputs": { "artifact_uploaded": "false" } },
            "unit-tests": { "result": "cancelled", "outputs": {} }
        }))
        .unwrap(),
    )
    .unwrap();
    let fixture = fixture_dir("pass");

    let output = Command::new(simit_bin())
        .current_dir(scratch.path())
        .args([
            "ci",
            "report",
            "--manifest",
            fixture.join("manifest.json").to_str().unwrap(),
            "--input-dir",
            fixture.to_str().unwrap(),
            "--native-jobs",
            needs_path.to_str().unwrap(),
            "--json-out",
            json_out.to_str().unwrap(),
        ])
        .output()
        .expect("run simit ci report");

    assert_eq!(output.status.code(), Some(2));
    let report: ReconciledReport =
        serde_json::from_str(&fs::read_to_string(&json_out).expect("read json"))
            .expect("decode report");
    assert_eq!(report.verdict, QualificationVerdict::Incomplete);
    assert!(
        report.raw_findings.iter().any(
            |f| f.rule.as_deref() == Some("artifact-upload-failed") && f.check_id == "rust/fmt"
        )
    );
    assert!(report.raw_findings.iter().any(|f| {
        f.rule.as_deref() == Some("native-job-contradiction") && f.check_id == "rust/unit-tests"
    }));
}

#[test]
fn cli_adapters_ingest_nix_group_harbor_ci_and_harbor_db_rehearsal_receipts() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let rev = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    // Manifest expecting checks fed by all 3 existing upstream receipt formats.
    let manifest_path = scratch.path().join("manifest.json");
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&json!({
            "schema": "simit.ci-manifest.v1",
            "run": {
                "revision": rev,
                "run_id": "777",
                "attempt": 1,
                "event": "pull_request",
                "profile": "pr-default"
            },
            "checks": [
                {
                    "id": "nix/checks.x86_64-linux.fmt",
                    "lane": "nix-group",
                    "required": true,
                    "applicability": { "state": "applicable" },
                    "execution_profile": { "runtime": "nix", "runner": "ubuntu-24.04", "timeout_seconds": 300 },
                    "receipt_path": "receipts/nix/fmt.receipt.json"
                },
                {
                    "id": "nix/checks.x86_64-linux.clippy",
                    "lane": "nix-group",
                    "required": true,
                    "applicability": { "state": "applicable" },
                    "execution_profile": { "runtime": "nix", "runner": "ubuntu-24.04", "timeout_seconds": 600 },
                    "receipt_path": "receipts/nix/clippy.receipt.json"
                },
                {
                    "id": "nix/checks.x86_64-linux.unattempted",
                    "lane": "nix-group",
                    "required": true,
                    "applicability": { "state": "applicable" },
                    "execution_profile": { "runtime": "nix", "runner": "ubuntu-24.04", "timeout_seconds": 600 },
                    "receipt_path": "receipts/nix/unattempted.receipt.json"
                },
                {
                    "id": "harbor-ci/cargo-fmt",
                    "lane": "rust",
                    "required": true,
                    "applicability": { "state": "applicable" },
                    "execution_profile": { "runtime": "cargo", "runner": "ubuntu-24.04", "timeout_seconds": 300 },
                    "receipt_path": "receipts/rust/fmt.receipt.json"
                },
                {
                    "id": "harbor-ci/cargo-test",
                    "lane": "rust",
                    "required": true,
                    "applicability": { "state": "applicable" },
                    "execution_profile": { "runtime": "cargo", "runner": "ubuntu-24.04", "timeout_seconds": 600 },
                    "receipt_path": "receipts/rust/test.receipt.json"
                },
                {
                    "id": "harbor-db/rehearsal",
                    "lane": "harbor-db",
                    "required": true,
                    "applicability": { "state": "applicable" },
                    "execution_profile": { "runtime": "harbor-db", "runner": "ubuntu-24.04", "timeout_seconds": 900 },
                    "receipt_path": "receipts/harbor-db/rehearsal.receipt.json"
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    // 1. simit.nix-group.v1 receipt (incomplete: 2 attempted, 1 unattempted).
    let group_dir = scratch.path().join("nix-group");
    fs::create_dir_all(group_dir.join("1")).unwrap();
    fs::write(
        group_dir.join("1/build.log"),
        "error: clippy failed on src/foo.rs:9\n",
    )
    .unwrap();
    let group_receipt = group_dir.join("receipt.json");
    fs::write(
        &group_receipt,
        serde_json::to_string_pretty(&json!({
            "schema": "simit.nix-group.v1",
            "head": rev,
            "tree": "cccccccccccccccccccccccccccccccccccccccc",
            "run": "777",
            "attempt": 1,
            "event": "pull_request",
            "complete": false,
            "results": [
                {
                    "installable": ".#checks.x86_64-linux.fmt",
                    "exit_status": 0,
                    "output_map_valid": true,
                    "evidence": "0",
                    "post_build_statuses": [],
                    "post_build_always_statuses": []
                },
                {
                    "installable": ".#checks.x86_64-linux.clippy",
                    "exit_status": 1,
                    "output_map_valid": false,
                    "evidence": "1",
                    "post_build_statuses": [],
                    "post_build_always_statuses": []
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    // 2. harbor-xtask PipelineReport JSON with verified run-bound provenance.
    let harbor_ci_path = scratch.path().join("harbor-ci-report.json");
    fs::write(
        &harbor_ci_path,
        serde_json::to_string_pretty(&json!({
            "success": false,
            "elapsed_ms": 4200,
            "revision": rev,
            "run_id": "777",
            "attempt": 1,
            "steps": [
                { "label": "cargo fmt", "success": true, "elapsed_ms": 200, "stdout": "", "stderr": "" },
                { "label": "cargo test", "success": false, "elapsed_ms": 4000, "stdout": "test foo ... FAILED", "stderr": "" }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    // 3. harbor-db.rehearsal-receipt.v1 JSON with TWO failing probes (receipt.failure keeps only first).
    let rehearsal_path = scratch.path().join("rehearsal-receipt.json");
    fs::write(
        &rehearsal_path,
        serde_json::to_string_pretty(&json!({
            "schema": "harbor-db.rehearsal-receipt.v1",
            "status": "failed",
            "database": "pink_raven",
            "revision": rev,
            "run_id": "777",
            "attempt": 1,
            "steps": [
                { "name": "migrate", "expect_exit": 0, "exit_code": 0, "error": null, "stderr_tail": "" }
            ],
            "probes": [
                { "name": "grant_policy", "sql": "SELECT check_grants()", "error": "DELETE granted on pack_grant_audit" },
                { "name": "invalid_indexes", "sql": "SELECT check_indexes()", "error": "invalid index idx_search_broken" }
            ],
            "failure": "probe grant_policy failed: DELETE granted on pack_grant_audit",
            "total_seconds": 12.5
        }))
        .unwrap(),
    )
    .unwrap();

    let json_out = scratch.path().join("out.json");
    let md_out = scratch.path().join("out.md");

    let output = Command::new(simit_bin())
        .current_dir(scratch.path())
        .args([
            "ci",
            "report",
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--nix-group-receipt",
            group_receipt.to_str().unwrap(),
            "--harbor-ci-report",
            harbor_ci_path.to_str().unwrap(),
            "--harbor-db-rehearsal",
            &format!("harbor-db/rehearsal={}", rehearsal_path.display()),
            "--json-out",
            json_out.to_str().unwrap(),
            "--markdown-out",
            md_out.to_str().unwrap(),
        ])
        .output()
        .expect("run simit ci report");

    // Incomplete because `nix/checks.x86_64-linux.unattempted` has no receipt.
    assert_eq!(output.status.code(), Some(2));

    let report: ReconciledReport =
        serde_json::from_str(&fs::read_to_string(&json_out).expect("read json"))
            .expect("decode report");
    assert_eq!(report.verdict, QualificationVerdict::Incomplete);

    // Passing checks stay passed.
    assert_eq!(
        report
            .accounting
            .iter()
            .find(|r| r.check_id == "nix/checks.x86_64-linux.fmt")
            .unwrap()
            .disposition,
        Disposition::Passed
    );
    assert_eq!(
        report
            .accounting
            .iter()
            .find(|r| r.check_id == "harbor-ci/cargo-fmt")
            .unwrap()
            .disposition,
        Disposition::Passed
    );
    // Unattempted Nix check failed closed as missing.
    assert!(report.raw_findings.iter().any(|f| {
        f.rule.as_deref() == Some("missing-receipt")
            && f.check_id == "nix/checks.x86_64-linux.unattempted"
    }));
    // Failed Nix check captured build.log excerpt.
    assert!(report.raw_findings.iter().any(|f| {
        f.check_id == "nix/checks.x86_64-linux.clippy"
            && f.raw_evidence.excerpt.contains("src/foo.rs:9")
    }));
    // Failed harbor-ci step captured test output.
    assert!(report.raw_findings.iter().any(|f| {
        f.check_id == "harbor-ci/cargo-test"
            && f.raw_evidence.excerpt.contains("test foo ... FAILED")
    }));
    // BOTH failed harbor-db rehearsal probes surfaced (not just receipt.failure's first error!).
    assert!(report.raw_findings.iter().any(|f| {
        f.check_id == "harbor-db/rehearsal" && f.subject.contains("probe:grant_policy")
    }));
    assert!(report.raw_findings.iter().any(|f| {
        f.check_id == "harbor-db/rehearsal" && f.subject.contains("probe:invalid_indexes")
    }));
}

#[cfg(unix)]
#[test]
fn cli_run_executes_independent_checks_without_masking_and_records_blocked_by() {
    let scratch = tempfile::tempdir().expect("tempdir");
    let rev = "dddddddddddddddddddddddddddddddddddddddd";
    let manifest_path = scratch.path().join("manifest.json");
    let commands_path = scratch.path().join("commands.json");
    let out_dir = scratch.path().join("run-out");
    let json_out = scratch.path().join("report.json");
    let md_out = scratch.path().join("report.md");

    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&json!({
            "schema": "simit.ci-manifest.v1",
            "run": {
                "revision": rev,
                "run_id": "local-42",
                "attempt": 1,
                "event": "local",
                "profile": "local"
            },
            "checks": [
                {
                    "id": "rust/compile",
                    "lane": "rust",
                    "required": true,
                    "applicability": { "state": "applicable" },
                    "execution_profile": { "runtime": "cargo", "runner": "local", "timeout_seconds": 30, "max_jobs": 2, "cores": 2 },
                    "receipt_path": "receipts/rust-compile.receipt.json"
                },
                {
                    "id": "rust/tests",
                    "lane": "rust",
                    "required": true,
                    "applicability": { "state": "applicable" },
                    "prerequisites": ["rust/compile"],
                    "execution_profile": { "runtime": "cargo", "runner": "local", "timeout_seconds": 30 },
                    "receipt_path": "receipts/rust-tests.receipt.json"
                },
                {
                    "id": "harbor-db/audit",
                    "lane": "harbor-db",
                    "required": true,
                    "applicability": { "state": "applicable" },
                    "execution_profile": { "runtime": "harbor-db", "runner": "local", "timeout_seconds": 30 },
                    "receipt_path": "receipts/harbor-db-audit.receipt.json"
                },
                {
                    "id": "rust/fmt",
                    "lane": "rust",
                    "required": true,
                    "applicability": { "state": "applicable" },
                    "execution_profile": { "runtime": "cargo", "runner": "local", "timeout_seconds": 30 },
                    "receipt_path": "receipts/rust-fmt.receipt.json"
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    // `rust/compile` fails (exit 7), `rust/tests` depends on it (must NOT run, must be blocked),
    // `harbor-db/audit` is independent and fails (exit 3), `rust/fmt` is independent and passes
    // while proving CARGO_BUILD_JOBS budget propagation.
    let marker_should_not_run = scratch.path().join("tests-ran-marker");
    fs::write(
        &commands_path,
        serde_json::to_string_pretty(&json!({
            "schema": "simit.ci-commands.v1",
            "commands": {
                "rust/compile": {
                    "argv": ["sh", "-c", "test \"$CARGO_BUILD_JOBS\" = 2 && echo compile broke >&2 && exit 7"]
                },
                "rust/tests": {
                    "argv": ["sh", "-c", format!("touch '{}' && exit 0", marker_should_not_run.display())]
                },
                "harbor-db/audit": {
                    "argv": ["sh", "-c", "echo baseline mismatch >&2 && exit 3"]
                },
                "rust/fmt": {
                    "argv": ["sh", "-c", "exit 0"]
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let output = Command::new(simit_bin())
        .current_dir(scratch.path())
        .args([
            "ci",
            "run",
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--commands",
            commands_path.to_str().unwrap(),
            "--out-dir",
            out_dir.to_str().unwrap(),
            "--json-out",
            json_out.to_str().unwrap(),
            "--markdown-out",
            md_out.to_str().unwrap(),
        ])
        .output()
        .expect("run simit ci run");

    assert_eq!(output.status.code(), Some(2));
    assert!(
        !marker_should_not_run.exists(),
        "blocked dependent check rust/tests must not execute when rust/compile failed"
    );

    let report: ReconciledReport =
        serde_json::from_str(&fs::read_to_string(&json_out).expect("read json"))
            .expect("decode report");
    assert_eq!(report.verdict, QualificationVerdict::Incomplete);
    assert_eq!(
        report
            .accounting
            .iter()
            .find(|r| r.check_id == "rust/compile")
            .unwrap()
            .disposition,
        Disposition::Failed
    );
    let tests_row = report
        .accounting
        .iter()
        .find(|r| r.check_id == "rust/tests")
        .unwrap();
    assert_eq!(tests_row.disposition, Disposition::Blocked);
    assert_eq!(tests_row.blocked_by, vec!["rust/compile"]);
    assert_eq!(
        report
            .accounting
            .iter()
            .find(|r| r.check_id == "harbor-db/audit")
            .unwrap()
            .disposition,
        Disposition::Failed
    );
    assert_eq!(
        report
            .accounting
            .iter()
            .find(|r| r.check_id == "rust/fmt")
            .unwrap()
            .disposition,
        Disposition::Passed
    );
    // Both independent failures produced fallback findings (neither masked the other).
    assert!(
        report
            .raw_findings
            .iter()
            .any(|f| f.check_id == "rust/compile")
    );
    assert!(
        report
            .raw_findings
            .iter()
            .any(|f| f.check_id == "harbor-db/audit")
    );
}
