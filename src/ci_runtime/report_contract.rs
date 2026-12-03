//! Versioned JSON interchange contracts for single-pass CI qualification and
//! fail-closed reporting.
//!
//! Deliberately decoupled from workflow rendering and from downstream/Harbor
//! Rust crates: external tools (`harbor-ci`, `harbor-db`, project CI runners)
//! communicate exclusively through these versioned JSON documents.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Schema identifier for the expected-check manifest.
pub const MANIFEST_SCHEMA: &str = "simit.ci-manifest.v1";
/// Schema identifier for per-check execution receipts.
pub const RECEIPT_SCHEMA: &str = "simit.ci-receipt.v1";
/// Schema identifier for structured findings documents.
pub const FINDINGS_SCHEMA: &str = "simit.ci-findings.v1";
/// Schema identifier for the reconciled single-pass qualification report.
pub const REPORT_SCHEMA: &str = "simit.ci-report.v1";

/// Identity of a single CI qualification run and attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunIdentity {
    /// Exact 40-character lowercase hex Git commit SHA under qualification.
    pub revision: String,
    /// Optional base revision when an explicit comparison baseline exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_revision: Option<String>,
    /// Provider or local run identifier (non-empty).
    pub run_id: String,
    /// 1-indexed attempt number within `run_id`.
    pub attempt: u64,
    /// Trigger event (`pull_request`, `push`, `manual`, `local`, etc.).
    pub event: String,
    /// Declared execution profile (e.g. `pr-default`, `trunk`, `local`).
    pub profile: String,
}

impl RunIdentity {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            is_git_sha(&self.revision),
            "run.revision must be a 40-character lowercase hex SHA"
        );
        if let Some(base) = &self.base_revision {
            ensure!(
                is_git_sha(base),
                "run.base_revision must be a 40-character lowercase hex SHA"
            );
        }
        ensure!(
            !self.run_id.trim().is_empty(),
            "run.run_id must not be empty"
        );
        ensure!(self.attempt >= 1, "run.attempt must be >= 1");
        ensure!(!self.event.trim().is_empty(), "run.event must not be empty");
        ensure!(
            !self.profile.trim().is_empty(),
            "run.profile must not be empty"
        );
        Ok(())
    }
}

/// Declared applicability of an expected check.
///
/// Unexplained skips are structurally unrepresentable: `NotApplicable` always
/// carries the selection rule and human-readable reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum Applicability {
    Applicable,
    NotApplicable {
        /// Identifier of the selection rule that excluded this check.
        rule: String,
        /// Concrete reason the rule excluded this check for this run.
        reason: String,
    },
}

impl Applicability {
    pub fn is_applicable(&self) -> bool {
        matches!(self, Self::Applicable)
    }

    pub fn validate(&self, check_id: &str) -> Result<()> {
        if let Self::NotApplicable { rule, reason } = self {
            ensure!(
                !rule.trim().is_empty(),
                "check {check_id}: not_applicable rule must not be empty"
            );
            ensure!(
                !reason.trim().is_empty(),
                "check {check_id}: not_applicable reason must not be empty"
            );
        }
        Ok(())
    }
}

/// Resource and runtime profile owned by the orchestrator for one check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecutionProfile {
    /// Execution runtime (`cargo`, `nix`, `harbor-db`, `custom`, etc.).
    pub runtime: String,
    /// Runner or pool selector (`ubuntu-24.04`, `crow-default`, `local`, etc.).
    pub runner: String,
    /// Maximum wall-clock seconds before timeout.
    pub timeout_seconds: u64,
    /// Optional single-owner concurrency cap (`max_jobs`) for this check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_jobs: Option<u32>,
    /// Optional CPU core cap for this check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cores: Option<u32>,
    /// Maximum bounded retries (0 for deterministic checks; >0 only for explicitly
    /// configured advisory/flaky tiers).
    #[serde(default)]
    pub retry_budget: u32,
}

impl ExecutionProfile {
    pub fn validate(&self, check_id: &str) -> Result<()> {
        ensure!(
            !self.runtime.trim().is_empty(),
            "check {check_id}: execution_profile.runtime must not be empty"
        );
        ensure!(
            !self.runner.trim().is_empty(),
            "check {check_id}: execution_profile.runner must not be empty"
        );
        ensure!(
            self.timeout_seconds > 0,
            "check {check_id}: execution_profile.timeout_seconds must be > 0"
        );
        if let Some(jobs) = self.max_jobs {
            ensure!(
                jobs > 0,
                "check {check_id}: execution_profile.max_jobs must be > 0"
            );
        }
        Ok(())
    }
}

/// One declared check in the Expected-Check Manifest.
///
/// The manifest—never the producer—owns the `required` policy and the unique
/// per-instance receipt path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExpectedCheck {
    /// Stable check identifier (unique within the manifest).
    pub id: String,
    /// Logical CI lane or job name used for native CI outcome correlation.
    pub lane: String,
    /// Whether this check gates qualification. Owned solely by the manifest.
    pub required: bool,
    /// Declared applicability rule and reason.
    pub applicability: Applicability,
    /// Genuine prerequisite check IDs whose outputs/state this check requires.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prerequisites: Vec<String>,
    /// Execution profile and resource limits.
    pub execution_profile: ExecutionProfile,
    /// Unique relative check-instance receipt path so retries/matrices never clobber.
    pub receipt_path: String,
}

/// Record Type 1: Expected-Check Manifest (`simit.ci-manifest.v1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExpectedCheckManifest {
    pub schema: String,
    pub run: RunIdentity,
    pub checks: Vec<ExpectedCheck>,
}

impl ExpectedCheckManifest {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema == MANIFEST_SCHEMA,
            "unsupported manifest schema `{}` (expected `{MANIFEST_SCHEMA}`)",
            self.schema
        );
        self.run.validate()?;
        ensure!(
            !self.checks.is_empty(),
            "manifest must declare at least one expected check"
        );
        let mut ids = BTreeSet::new();
        let mut receipt_paths = BTreeSet::new();
        for check in &self.checks {
            ensure!(
                is_valid_id(&check.id),
                "invalid check id `{}`: use ASCII lowercase, digits, '.', '_', '-', '/'",
                check.id
            );
            ensure!(
                ids.insert(check.id.as_str()),
                "duplicate expected check id `{}`",
                check.id
            );
            ensure!(
                is_valid_id(&check.lane),
                "check {}: invalid lane `{}`",
                check.id,
                check.lane
            );
            check.applicability.validate(&check.id)?;
            check.execution_profile.validate(&check.id)?;
            ensure!(
                is_safe_relative_path(&check.receipt_path),
                "check {}: receipt_path `{}` must be a safe relative path",
                check.id,
                check.receipt_path
            );
            ensure!(
                receipt_paths.insert(check.receipt_path.as_str()),
                "duplicate receipt_path `{}` on check `{}`",
                check.receipt_path,
                check.id
            );
        }

        // Validate prerequisites reference declared checks and form a DAG.
        let prereq_map: BTreeMap<&str, &[String]> = self
            .checks
            .iter()
            .map(|c| (c.id.as_str(), c.prerequisites.as_slice()))
            .collect();
        for check in &self.checks {
            let mut seen = BTreeSet::new();
            for prereq in &check.prerequisites {
                ensure!(
                    prereq != &check.id,
                    "check `{}` cannot depend on itself",
                    check.id
                );
                ensure!(
                    ids.contains(prereq.as_str()),
                    "check `{}` references undeclared prerequisite `{prereq}`",
                    check.id
                );
                ensure!(
                    seen.insert(prereq.as_str()),
                    "check `{}` lists duplicate prerequisite `{prereq}`",
                    check.id
                );
            }
        }
        detect_prerequisite_cycle(&prereq_map)?;
        Ok(())
    }
}

/// Terminal disposition for every declared check.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Passed,
    Failed,
    Blocked,
    Cancelled,
    TimedOut,
    InfrastructureError,
    NotApplicable,
}

/// Producer metadata identifying the binary/adapter that emitted a receipt or findings document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProducerInfo {
    /// Producer name (e.g. `simit`, `harbor-ci`, `harbor-db`, `pink-raven-ci`).
    pub name: String,
    /// Producer version or commit SHA.
    pub version: String,
    /// Producer-local schema or format identifier (optional detail).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
}

impl ProducerInfo {
    pub fn validate(&self, context: &str) -> Result<()> {
        ensure!(
            !self.name.trim().is_empty(),
            "{context}: producer.name must not be empty"
        );
        ensure!(
            !self.version.trim().is_empty(),
            "{context}: producer.version must not be empty"
        );
        Ok(())
    }
}

/// Record Type 2: Per-Check Execution Receipt (`simit.ci-receipt.v1`).
///
/// Written atomically to the unique check-instance path declared by the
/// manifest. Deliberately carries NO `required` flag: the manifest owns policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecutionReceipt {
    pub schema: String,
    pub check_id: String,
    pub revision: String,
    pub run_id: String,
    pub attempt: u64,
    pub disposition: Disposition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_ref: Option<String>,
    /// Prerequisite check IDs that caused `disposition == Blocked`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_by: Vec<String>,
    /// Required when `disposition == NotApplicable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_applicable_rule: Option<String>,
    /// Required when `disposition == NotApplicable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_applicable_reason: Option<String>,
    /// Optional relative path to the check's `simit.ci-findings.v1` file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub findings_ref: Option<String>,
    pub producer: ProducerInfo,
}

impl ExecutionReceipt {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema == RECEIPT_SCHEMA,
            "unsupported receipt schema `{}` (expected `{RECEIPT_SCHEMA}`)",
            self.schema
        );
        ensure!(
            is_valid_id(&self.check_id),
            "receipt has invalid check_id `{}`",
            self.check_id
        );
        ensure!(
            is_git_sha(&self.revision),
            "receipt {}: revision must be a 40-character lowercase hex SHA",
            self.check_id
        );
        ensure!(
            !self.run_id.trim().is_empty(),
            "receipt {}: run_id must not be empty",
            self.check_id
        );
        ensure!(
            self.attempt >= 1,
            "receipt {}: attempt must be >= 1",
            self.check_id
        );
        self.producer
            .validate(&format!("receipt {}", self.check_id))?;

        match self.disposition {
            Disposition::Passed => {
                if let Some(code) = self.exit_code {
                    ensure!(
                        code == 0,
                        "receipt {}: disposition is passed but exit_code is {code}",
                        self.check_id
                    );
                }
                ensure!(
                    self.signal.is_none(),
                    "receipt {}: disposition is passed but signal is set",
                    self.check_id
                );
                ensure!(
                    self.blocked_by.is_empty(),
                    "receipt {}: passed receipt must not declare blocked_by",
                    self.check_id
                );
            }
            Disposition::Blocked => {
                ensure!(
                    !self.blocked_by.is_empty(),
                    "receipt {}: blocked disposition requires non-empty blocked_by",
                    self.check_id
                );
            }
            Disposition::NotApplicable => {
                ensure!(
                    self.not_applicable_rule
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty()),
                    "receipt {}: not_applicable requires non-empty not_applicable_rule",
                    self.check_id
                );
                ensure!(
                    self.not_applicable_reason
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty()),
                    "receipt {}: not_applicable requires non-empty not_applicable_reason",
                    self.check_id
                );
                ensure!(
                    self.blocked_by.is_empty(),
                    "receipt {}: not_applicable receipt must not declare blocked_by",
                    self.check_id
                );
            }
            Disposition::Failed
            | Disposition::Cancelled
            | Disposition::TimedOut
            | Disposition::InfrastructureError => {
                ensure!(
                    self.blocked_by.is_empty(),
                    "receipt {}: {:?} receipt must not declare blocked_by",
                    self.check_id,
                    self.disposition
                );
            }
        }
        if let Some(findings_ref) = &self.findings_ref {
            ensure!(
                is_safe_relative_path(findings_ref),
                "receipt {}: findings_ref `{findings_ref}` must be a safe relative path",
                self.check_id
            );
        }
        Ok(())
    }
}

/// Finding severity level.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
    Info,
}

/// Epistemic confidence of a finding's diagnosis.
///
/// Keeps observation strictly separate from hypothesis.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosisStatus {
    /// Proven by deterministic tool/catalog evidence recorded in `provenance`.
    Confirmed,
    /// Plausible inference from correlated evidence; not deterministically proven.
    Suspected,
    /// Failure observed without an established root cause.
    Unknown,
}

/// Epistemic confidence of a suggested next action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    /// Exact, mechanically verified fix backed by confirmed provenance.
    Deterministic,
    /// Best-effort heuristic guidance; operator should verify before applying.
    Heuristic,
    /// Next diagnostic step when root cause is unknown or ambiguous.
    Investigate,
}

/// Source or catalog location of a finding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Location {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
}

/// Bounded raw evidence backing an observation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub excerpt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sqlstate: Option<String>,
}

/// Evidence-backed diagnosis attached to a finding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Diagnosis {
    pub status: DiagnosisStatus,
    pub summary: String,
    /// Explicit provenance references (compiler codes, catalog queries, checksum diffs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provenance: Vec<String>,
}

/// Actionable next step attached to a finding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SuggestedAction {
    pub kind: ActionKind,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// Baseline comparison status for optional PR attribution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AttributionStatus {
    New,
    Existing,
    Unknown,
}

/// Explicit comparison-baseline provenance for PR attribution.
///
/// Absent in Milestone 1 unless a matching baseline artifact exists; never
/// allows a pre-existing required failure to pass silently.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Attribution {
    pub status: AttributionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_ref: Option<String>,
}

impl Attribution {
    pub fn validate(&self, context: &str) -> Result<()> {
        if let Some(base) = &self.base_revision {
            ensure!(
                is_git_sha(base),
                "{context}: attribution.base_revision must be a 40-character lowercase hex SHA"
            );
        }
        if matches!(
            self.status,
            AttributionStatus::New | AttributionStatus::Existing
        ) {
            ensure!(
                self.base_revision.is_some(),
                "{context}: attribution `{:?}` requires base_revision",
                self.status
            );
            ensure!(
                self.comparison_profile
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty()),
                "{context}: attribution `{:?}` requires comparison_profile",
                self.status
            );
            ensure!(
                self.baseline_ref
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty()),
                "{context}: attribution `{:?}` requires baseline_ref",
                self.status
            );
        }
        Ok(())
    }
}

/// One structured diagnostic finding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    /// Optional stable defect/assertion ID (used for deterministic verification).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Check ID that emitted this finding.
    pub check_id: String,
    /// Deterministic key used to merge exact duplicate observations in display.
    pub fingerprint: String,
    /// Hierarchical category (e.g. `lint/clippy`, `database/grants`, `ci/reporting`).
    pub category: String,
    /// Specific rule or error code (e.g. `clippy::unwrap_used`, `sqlstate.23502`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    pub severity: Severity,
    /// Affected crate, test, migration, table, role, or derivation.
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
    /// Observable factual description of what broke (no speculation).
    pub what_broke: String,
    pub raw_evidence: Evidence,
    pub diagnosis: Diagnosis,
    pub suggested_action: SuggestedAction,
    /// Confirmed prerequisite check IDs blocking this subject, if any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_by: Vec<String>,
    /// Suspected related finding fingerprints (presentation link only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_fingerprints: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<Attribution>,
}

impl Finding {
    pub fn validate(&self, expected_check_id: &str) -> Result<()> {
        let ctx = format!("finding `{}`", self.fingerprint);
        ensure!(
            self.check_id == expected_check_id,
            "{ctx}: check_id `{}` does not match document check_id `{expected_check_id}`",
            self.check_id
        );
        ensure!(
            !self.fingerprint.trim().is_empty(),
            "finding on {expected_check_id}: fingerprint must not be empty"
        );
        ensure!(
            !self.category.trim().is_empty(),
            "{ctx}: category must not be empty"
        );
        ensure!(
            !self.subject.trim().is_empty(),
            "{ctx}: subject must not be empty"
        );
        ensure!(
            !self.what_broke.trim().is_empty(),
            "{ctx}: what_broke must not be empty"
        );
        ensure!(
            !self.diagnosis.summary.trim().is_empty(),
            "{ctx}: diagnosis.summary must not be empty"
        );
        if self.diagnosis.status == DiagnosisStatus::Confirmed {
            ensure!(
                !self.diagnosis.provenance.is_empty(),
                "{ctx}: confirmed diagnosis requires at least one provenance entry"
            );
        }
        ensure!(
            !self.suggested_action.summary.trim().is_empty(),
            "{ctx}: suggested_action.summary must not be empty"
        );
        if self.suggested_action.kind == ActionKind::Deterministic {
            ensure!(
                self.diagnosis.status == DiagnosisStatus::Confirmed,
                "{ctx}: deterministic suggested_action requires a confirmed diagnosis"
            );
        }
        if let Some(attribution) = &self.attribution {
            attribution.validate(&ctx)?;
        }
        Ok(())
    }
}

/// Record Type 3: Per-Check Structured Findings Document (`simit.ci-findings.v1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FindingsDocument {
    pub schema: String,
    pub check_id: String,
    pub revision: String,
    pub run_id: String,
    pub attempt: u64,
    pub producer: ProducerInfo,
    pub findings: Vec<Finding>,
}

impl FindingsDocument {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema == FINDINGS_SCHEMA,
            "unsupported findings schema `{}` (expected `{FINDINGS_SCHEMA}`)",
            self.schema
        );
        ensure!(
            is_valid_id(&self.check_id),
            "findings document has invalid check_id `{}`",
            self.check_id
        );
        ensure!(
            is_git_sha(&self.revision),
            "findings {}: revision must be a 40-character lowercase hex SHA",
            self.check_id
        );
        ensure!(
            !self.run_id.trim().is_empty(),
            "findings {}: run_id must not be empty",
            self.check_id
        );
        ensure!(
            self.attempt >= 1,
            "findings {}: attempt must be >= 1",
            self.check_id
        );
        self.producer
            .validate(&format!("findings {}", self.check_id))?;
        for finding in &self.findings {
            finding.validate(&self.check_id)?;
        }
        Ok(())
    }
}

/// Native CI provider job status fed into reconciliation alongside receipts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NativeJobStatus {
    Passed,
    Failed,
    Cancelled,
    TimedOut,
    Skipped,
    Unknown,
}

/// Native CI outcome for one lane/job (from GitHub `needs.<job>.result`, Crow
/// step status, or local supervisor status).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NativeJobOutcome {
    pub lane: String,
    pub status: NativeJobStatus,
    /// Whether artifact upload/handoff succeeded for this lane.
    #[serde(default = "default_true")]
    pub artifact_uploaded: bool,
}

fn default_true() -> bool {
    true
}

/// Overall qualification verdict of a reconciled single-pass run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QualificationVerdict {
    /// Every required, applicable check has valid success evidence.
    Passed,
    /// All required checks produced valid evidence, and at least one failed.
    Failed,
    /// Qualification is incomplete (missing/malformed/stale/wrong-revision receipt,
    /// cancelled/timed-out/blocked required check, or artifact upload failure).
    Incomplete,
}

impl QualificationVerdict {
    pub fn gate_exit_code(self) -> i32 {
        match self {
            Self::Passed => 0,
            Self::Failed => 1,
            Self::Incomplete => 2,
        }
    }
}

/// Complete accounting record for one declared check in the final report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckAccounting {
    pub check_id: String,
    pub lane: String,
    pub required: bool,
    pub manifest_applicable: bool,
    pub disposition: Disposition,
    pub receipt_valid: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_job_status: Option<NativeJobStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_by: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_applicable_rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_applicable_reason: Option<String>,
    pub finding_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reconciliation_errors: Vec<String>,
}

/// Reference to one raw occurrence inside `ReconciledReport::raw_findings`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OccurrenceRef {
    /// Index into `ReconciledReport::raw_findings`.
    pub raw_index: usize,
    pub check_id: String,
    pub subject: String,
}

/// Conservative 3-level presentation group (never alters qualification verdict).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupedFinding {
    pub fingerprint: String,
    pub category: String,
    pub severity: Severity,
    pub diagnosis_status: DiagnosisStatus,
    pub primary: Finding,
    /// Level 1: exact duplicate occurrences merged in display.
    pub occurrence_count: usize,
    pub occurrences: Vec<OccurrenceRef>,
    /// Level 2: confirmed `blocked_by` prerequisite check IDs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub confirmed_blocked_by: Vec<String>,
    /// Level 2 inverse: check IDs confirmed blocked by this finding's check.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks_checks: Vec<String>,
    /// Level 3: suspected related fingerprints (linked without claiming shared cause).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suspected_related_fingerprints: Vec<String>,
}

/// Complete reconciled single-pass qualification report (`simit.ci-report.v1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReconciledReport {
    pub schema: String,
    pub run: RunIdentity,
    pub verdict: QualificationVerdict,
    pub gate_exit_code: i32,
    pub accounting: Vec<CheckAccounting>,
    /// Every raw finding (including reconciliation findings) preserved verbatim.
    pub raw_findings: Vec<Finding>,
    /// Conservative 3-level display grouping derived solely from `raw_findings` and `accounting`.
    pub grouped_findings: Vec<GroupedFinding>,
}

/// Generate the canonical JSON Schema document for a named contract record.
pub fn contract_schema_json(name: &str) -> Result<String> {
    let schema = match name {
        "ci-manifest.v1" => serde_json::to_value(schemars::schema_for!(ExpectedCheckManifest))?,
        "ci-receipt.v1" => serde_json::to_value(schemars::schema_for!(ExecutionReceipt))?,
        "ci-findings.v1" => serde_json::to_value(schemars::schema_for!(FindingsDocument))?,
        "ci-report.v1" => serde_json::to_value(schemars::schema_for!(ReconciledReport))?,
        other => bail!("unknown CI contract schema `{other}`"),
    };
    let mut rendered = serde_json::to_string_pretty(&schema)?;
    rendered.push('\n');
    Ok(rendered)
}

pub(crate) fn is_git_sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn is_valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.starts_with('/')
        && !value.ends_with('/')
        && !value.contains("..")
        && value.bytes().all(|byte| {
            matches!(
                byte,
                b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-' | b'/'
            )
        })
}

pub(crate) fn is_safe_relative_path(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('/')
        && !value.contains('\\')
        && !value.contains('\0')
        && value
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

fn detect_prerequisite_cycle(edges: &BTreeMap<&str, &[String]>) -> Result<()> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Visiting,
        Visited,
    }

    fn dfs<'a>(
        node: &'a str,
        edges: &BTreeMap<&'a str, &'a [String]>,
        states: &mut BTreeMap<&'a str, State>,
    ) -> Result<()> {
        states.insert(node, State::Visiting);
        if let Some(prereqs) = edges.get(node) {
            for prereq in *prereqs {
                match states.get(prereq.as_str()).copied() {
                    Some(State::Visiting) => {
                        bail!("prerequisite cycle detected involving `{node}` -> `{prereq}`");
                    }
                    Some(State::Visited) => {}
                    None => dfs(prereq.as_str(), edges, states)?,
                }
            }
        }
        states.insert(node, State::Visited);
        Ok(())
    }

    let mut states = BTreeMap::new();
    for &node in edges.keys() {
        if !states.contains_key(node) {
            dfs(node, edges, &mut states)?;
        }
    }
    Ok(())
}
