//! Incremental repository hygiene codemod (`simit offload migrate`) for
//! `.envrc`, `.cargo/config[.toml]`, and `flake.nix`.
//!
//! Operates strictly on a single Git repository, defaults to report-only,
//! binds every planned edit to SHA-256 file and hunk digests, refuses dirty
//! Git trees on `--apply`, refuses ambiguous shell control flow, and gates
//! host-policy retirements behind `--allow-host-policy-retirement`.

use std::collections::BTreeSet;
use std::fmt;
use std::fmt::Write as _;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail, ensure};
use rnix::ast::{Attr, AttrSet, Entry, Expr, HasEntry};
use serde::Serialize;
use sha2::{Digest, Sha256};
use toml_edit::{DocumentMut, Item, TableLike};

use crate::cli::OffloadMigrateCommand;
use crate::render::diff::unified_diff;

/// Typed exit code for `--check` drift or refused ambiguous control flow.
#[derive(Debug)]
pub struct OffloadMigrateExit {
    code: i32,
    message: String,
}

impl OffloadMigrateExit {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub const fn code(&self) -> i32 {
        self.code
    }
}

impl fmt::Display for OffloadMigrateExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for OffloadMigrateExit {}

/// Finding classification for items that are intentionally NOT auto-edited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum FindingStatus {
    ManualReviewRequired,
    HostPolicyRetirementRequired,
}

/// Non-destructive diagnostic surfaced during migration planning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MigrationFinding {
    pub relative_path: PathBuf,
    pub rule_id: String,
    pub status: FindingStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    pub message: String,
}

/// Digest-bound logical transformation hunk inside a file plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DigestBoundHunk {
    pub rule_id: String,
    pub description: String,
    pub start_line: usize,
    pub end_line: usize,
    pub before_sha256: String,
    pub after_sha256: String,
}

/// Complete digest-bound rewrite plan for a single tracked repository file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileMigrationPlan {
    pub relative_path: PathBuf,
    pub before_sha256: String,
    pub after_sha256: String,
    #[serde(skip_serializing)]
    pub before_content: String,
    #[serde(skip_serializing)]
    pub after_content: String,
    pub hunks: Vec<DigestBoundHunk>,
}

/// Complete single-repository offload hygiene migration plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OffloadMigratePlan {
    pub repo_root: PathBuf,
    pub dirty_working_tree: bool,
    pub allow_host_policy_retirement: bool,
    pub edits: Vec<FileMigrationPlan>,
    pub findings: Vec<MigrationFinding>,
}

impl OffloadMigratePlan {
    pub fn has_pending_edits(&self) -> bool {
        !self.edits.is_empty()
    }

    pub fn has_ambiguous_control_flow(&self) -> bool {
        self.findings
            .iter()
            .any(|f| f.rule_id == "envrc.ambiguous-shell-control-flow")
    }

    pub fn has_manual_review(&self) -> bool {
        self.findings
            .iter()
            .any(|f| f.status == FindingStatus::ManualReviewRequired)
    }

    /// Render digest-annotated unified diffs for all planned edits.
    /// Returns an empty string when there are no pending edits.
    pub fn render_diff(&self) -> String {
        let mut out = String::new();
        for edit in &self.edits {
            let rules: Vec<&str> = edit.hunks.iter().map(|h| h.rule_id.as_str()).collect();
            writeln!(
                out,
                "# digest-bound-hunk path={} before=sha256:{} after=sha256:{} rules={}",
                edit.relative_path.display(),
                edit.before_sha256,
                edit.after_sha256,
                rules.join(",")
            )
            .expect("write");
            out.push_str(&unified_diff(
                &edit.relative_path.display().to_string(),
                &edit.before_content,
                &edit.after_content,
            ));
        }
        out
    }
}

/// CLI entrypoint for `simit offload migrate`.
pub fn run(command: &OffloadMigrateCommand) -> Result<()> {
    let target = match &command.repo {
        Some(path) => path.as_std_path().to_path_buf(),
        None => std::env::current_dir().context("reading current working directory")?,
    };
    let plan = plan_offload_migration(&target, command.allow_host_policy_retirement)?;

    if command.apply {
        if command.diff {
            let diff = plan.render_diff();
            if !diff.is_empty() {
                print!("{diff}");
            }
        }
        apply_offload_migration(&plan)?;
        if command.json {
            println!("{}", serde_json::to_string_pretty(&plan)?);
        } else {
            print_human_summary(&plan, true);
        }
        return Ok(());
    }

    if command.json {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    } else {
        if command.diff {
            let diff = plan.render_diff();
            if !diff.is_empty() {
                print!("{diff}");
            }
        }
        if !command.diff || plan.has_pending_edits() || !plan.findings.is_empty() {
            print_human_summary(&plan, false);
        }
    }

    if command.check {
        if plan.has_ambiguous_control_flow() {
            return Err(OffloadMigrateExit::new(
                1,
                "offload migrate refused ambiguous shell control flow in .envrc (manual-review-required)",
            )
            .into());
        }
        if plan.has_pending_edits() {
            return Err(OffloadMigrateExit::new(
                1,
                format!(
                    "offload migrate found {} file(s) with pending hygiene updates; run `simit offload migrate --apply`",
                    plan.edits.len()
                ),
            )
            .into());
        }
    }
    Ok(())
}

fn print_human_summary(plan: &OffloadMigratePlan, applied: bool) {
    if plan.edits.is_empty() && plan.findings.is_empty() {
        return;
    }
    for edit in &plan.edits {
        let action = if applied { "applied" } else { "pending" };
        let rules: Vec<&str> = edit.hunks.iter().map(|h| h.rule_id.as_str()).collect();
        println!(
            "{action}: {} (before=sha256:{} after=sha256:{} rules={})",
            edit.relative_path.display(),
            &edit.before_sha256[..12],
            &edit.after_sha256[..12],
            rules.join(",")
        );
    }
    for finding in &plan.findings {
        let status = match finding.status {
            FindingStatus::ManualReviewRequired => "manual-review-required",
            FindingStatus::HostPolicyRetirementRequired => "host-policy-retirement-required",
        };
        if let Some(line) = finding.line {
            println!(
                "{status}: {}:{} [{}] {}",
                finding.relative_path.display(),
                line,
                finding.rule_id,
                finding.message
            );
        } else {
            println!(
                "{status}: {} [{}] {}",
                finding.relative_path.display(),
                finding.rule_id,
                finding.message
            );
        }
    }
}

/// Plan offload hygiene migrations for a single Git repository without writing
/// any files.
pub fn plan_offload_migration(
    repo_path: &Path,
    allow_host_policy_retirement: bool,
) -> Result<OffloadMigratePlan> {
    let repo_root = resolve_single_git_repo_root(repo_path)?;
    let dirty_working_tree = git_working_tree_is_dirty(&repo_root)?;

    let mut edits = Vec::new();
    let mut findings = Vec::new();

    // (a) & (b): .envrc hygiene
    let envrc_rel = PathBuf::from(".envrc");
    let envrc_path = repo_root.join(&envrc_rel);
    if envrc_path.is_file() {
        let content = fs::read_to_string(&envrc_path)
            .with_context(|| format!("reading {}", envrc_path.display()))?;
        plan_envrc_migration(
            &envrc_rel,
            &content,
            allow_host_policy_retirement,
            &mut edits,
            &mut findings,
        )?;
    }

    // (c): .cargo/config.toml or .cargo/config lossless deduplication
    for candidate in [".cargo/config.toml", ".cargo/config"] {
        let rel = PathBuf::from(candidate);
        let full = repo_root.join(&rel);
        if full.is_file() {
            let content =
                fs::read_to_string(&full).with_context(|| format!("reading {}", full.display()))?;
            plan_cargo_config_migration(&rel, &content, &mut edits, &mut findings);
        }
    }

    // (d): flake.nix stale nixConfig cache keys
    let flake_rel = PathBuf::from("flake.nix");
    let flake_path = repo_root.join(&flake_rel);
    if flake_path.is_file() {
        let content = fs::read_to_string(&flake_path)
            .with_context(|| format!("reading {}", flake_path.display()))?;
        plan_flake_nix_config_migration(
            &flake_rel,
            &content,
            allow_host_policy_retirement,
            &mut edits,
            &mut findings,
        )?;
    }

    Ok(OffloadMigratePlan {
        repo_root,
        dirty_working_tree,
        allow_host_policy_retirement,
        edits,
        findings,
    })
}

/// Apply all digest-bound hunks in a migration plan after verifying that the
/// Git working tree is clean, no ambiguous shell control flow blocks the plan,
/// and every target file still matches its planned `before_sha256` digest.
pub fn apply_offload_migration(plan: &OffloadMigratePlan) -> Result<()> {
    if plan.dirty_working_tree || git_working_tree_is_dirty(&plan.repo_root)? {
        bail!(
            "refusing offload migrate --apply on dirty git tree at {}; commit or stash local changes first",
            plan.repo_root.display()
        );
    }
    if plan.has_ambiguous_control_flow() {
        bail!(
            "refusing offload migrate --apply: ambiguous shell control flow detected in .envrc (manual-review-required)"
        );
    }

    // Verify all digests before mutating any file (fail-closed preflight).
    for edit in &plan.edits {
        let full = plan.repo_root.join(&edit.relative_path);
        let current = fs::read_to_string(&full)
            .with_context(|| format!("reading {} for digest verification", full.display()))?;
        let current_sha = sha256_hex(current.as_bytes());
        ensure!(
            current_sha == edit.before_sha256,
            "digest mismatch for {}: expected sha256:{}, found sha256:{}",
            edit.relative_path.display(),
            edit.before_sha256,
            current_sha
        );
    }

    // Apply atomically via sibling temp file + rename.
    for edit in &plan.edits {
        let full = plan.repo_root.join(&edit.relative_path);
        let parent = full
            .parent()
            .ok_or_else(|| anyhow!("target path {} has no parent directory", full.display()))?;
        let permissions = fs::metadata(&full)?.permissions();
        let mut temp = tempfile::NamedTempFile::new_in(parent)
            .with_context(|| format!("creating temp file in {}", parent.display()))?;
        std::io::Write::write_all(&mut temp, edit.after_content.as_bytes())
            .with_context(|| format!("writing migrated content for {}", full.display()))?;
        fs::set_permissions(temp.path(), permissions)?;
        temp.persist(&full)
            .map_err(|err| err.error)
            .with_context(|| format!("replacing {}", full.display()))?;
    }

    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn resolve_single_git_repo_root(path: &Path) -> Result<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .with_context(|| format!("running git rev-parse in {}", path.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "offload migrate requires a Git repository at {}: {}",
            path.display(),
            stderr.trim()
        );
    }
    let root = String::from_utf8(output.stdout)
        .context("non-UTF-8 git repository root")?
        .trim()
        .to_owned();
    ensure!(!root.is_empty(), "empty git repository root");
    Ok(PathBuf::from(root))
}

fn git_working_tree_is_dirty(repo_root: &Path) -> Result<bool> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .output()
        .with_context(|| format!("checking git status in {}", repo_root.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "git status failed in {}: {}",
            repo_root.display(),
            stderr.trim()
        );
    }
    Ok(!String::from_utf8_lossy(&output.stdout).trim().is_empty())
}

// ---------------------------------------------------------------------------
// Rules (a) & (b): .envrc parsing via tree-sitter-bash
// ---------------------------------------------------------------------------

const CONTROL_FLOW_KINDS: &[&str] = &[
    "if_statement",
    "for_statement",
    "c_style_for_statement",
    "while_statement",
    "case_statement",
    "function_definition",
    "compound_statement",
    "subshell",
    "list",
    "pipeline",
];

fn contains_migration_target_token(text: &str) -> bool {
    text.contains("nix-opencode-lsp")
        || text.contains("opencode-lsp")
        || text.contains("harbor-rs")
        || text.contains("min-free")
        || text.contains("RUSTC_WRAPPER")
        || text.contains("rust-default-")
        || text.contains("use flake")
}

fn detect_complex_custom_shell(content: &str) -> Vec<(usize, &'static str)> {
    let mut reasons = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let line_no = idx + 1;
        if trimmed.contains("use_flake_isolated") {
            reasons.push((line_no, "custom `use_flake_isolated` shell helper"));
        }
        if trimmed
            .split_whitespace()
            .any(|tok| tok == "--impure" || tok.trim_matches(['\'', '"']) == "--impure")
        {
            reasons.push((line_no, "`--impure` flake evaluation"));
        }
        if is_custom_cache_home_directive(trimmed, "CARGO_HOME") {
            reasons.push((line_no, "custom `CARGO_HOME` override"));
        }
        if is_custom_cache_home_directive(trimmed, "XDG_CACHE_HOME") {
            reasons.push((line_no, "custom `XDG_CACHE_HOME` override"));
        }
    }
    reasons
}

fn is_custom_cache_home_directive(trimmed_line: &str, var: &str) -> bool {
    let prefix_assign = format!("{var}=");
    let prefix_export = format!("export {var}=");
    let prefix_unset = format!("unset {var}");
    trimmed_line.starts_with(&prefix_assign)
        || trimmed_line.starts_with(&prefix_export)
        || trimmed_line == prefix_unset
        || trimmed_line.starts_with(&format!("{prefix_unset} "))
}

fn is_opencode_lsp_watch_file(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("watch_file") else {
        return false;
    };
    if !rest.starts_with(char::is_whitespace) {
        return false;
    }
    let args: Vec<&str> = rest.split_whitespace().collect();
    !args.is_empty()
        && args.iter().all(|arg| {
            let clean = arg.trim_matches(['\'', '"']);
            clean.contains("../nix-opencode-lsp/")
                || clean.ends_with("/nix-opencode-lsp/lib/default.nix")
        })
}

fn strip_opencode_lsp_from_mixed_watch_file(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix("watch_file")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let args: Vec<&str> = rest.split_whitespace().collect();
    let has_lsp = args.iter().any(|arg| {
        let clean = arg.trim_matches(['\'', '"']);
        clean.contains("../nix-opencode-lsp/")
    });
    let kept: Vec<&str> = args
        .into_iter()
        .filter(|arg| {
            let clean = arg.trim_matches(['\'', '"']);
            !clean.contains("../nix-opencode-lsp/")
        })
        .collect();
    if has_lsp && !kept.is_empty() {
        let indent_len = line.len() - line.trim_start().len();
        let indent = &line[..indent_len];
        Some(format!("{indent}watch_file {}", kept.join(" ")))
    } else {
        None
    }
}

fn is_opencode_lsp_use_flake(trimmed: &str) -> bool {
    let has_use_flake = trimmed.starts_with("use flake ") || trimmed.contains(" use flake ");
    if !has_use_flake {
        return false;
    }
    let is_harbor = trimmed.contains("harbor-rs") || trimmed.contains("harbor.git");
    let is_lsp_attr = trimmed.contains("#opencode-lsp") || trimmed.contains("#rust-opencode-lsp");
    is_harbor && is_lsp_attr
}

fn is_standalone_min_free_zero(trimmed: &str) -> bool {
    let normalized = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
    let Some(rhs) = normalized.strip_prefix("NIX_CONFIG=") else {
        return false;
    };
    let compact = rhs.trim().replace([' ', '\t'], "");
    let unquoted = compact.trim_matches(['"', '\'']);
    matches!(
        unquoted,
        "min-free=0"
            | "${NIX_CONFIG:-}\"$'\\nmin-free=0"
            | "${NIX_CONFIG:-}\\nmin-free=0"
            | "${NIX_CONFIG:+$NIX_CONFIG$'\\n'}min-free=0"
    )
}

fn strip_inline_min_free_zero_prefix(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let indent = &line[..line.len() - trimmed.len()];
    if !trimmed.starts_with("NIX_CONFIG=") {
        return None;
    }
    let idx = trimmed.find(" use flake")?;
    let prefix = trimmed[..idx].trim();
    if is_standalone_min_free_zero(prefix) {
        let remainder = trimmed[idx + 1..].trim_start();
        Some(format!("{indent}{remainder}"))
    } else {
        None
    }
}

fn is_hardcoded_rust_default_store_line(trimmed: &str) -> bool {
    let contains_store_rust = trimmed.contains("/nix/store/") && trimmed.contains("-rust-default-");
    contains_store_rust
        && (trimmed.starts_with("PATH_add ")
            || trimmed.starts_with("export PATH=")
            || trimmed.starts_with("PATH=")
            || trimmed.starts_with("export RUSTC=")
            || trimmed.starts_with("RUSTC=")
            || trimmed.starts_with("export RUSTDOC=")
            || trimmed.starts_with("RUSTDOC="))
}

fn is_rustc_wrapper_empty_line(trimmed: &str) -> bool {
    let normalized = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
    matches!(
        normalized,
        "RUSTC_WRAPPER=\"\""
            | "RUSTC_WRAPPER=''"
            | "RUSTC_WRAPPER="
            | "RUSTC_WORKSPACE_WRAPPER=\"\""
            | "RUSTC_WORKSPACE_WRAPPER=''"
            | "RUSTC_WORKSPACE_WRAPPER="
    )
}

fn plan_envrc_migration(
    relative_path: &Path,
    content: &str,
    allow_host_policy_retirement: bool,
    edits: &mut Vec<FileMigrationPlan>,
    findings: &mut Vec<MigrationFinding>,
) -> Result<()> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .context("loading tree-sitter-bash language")?;
    let tree = parser
        .parse(content, None)
        .context("parsing .envrc with tree-sitter-bash")?;
    let root = tree.root_node();

    if root.has_error() {
        findings.push(MigrationFinding {
            relative_path: relative_path.to_path_buf(),
            rule_id: "envrc.ambiguous-shell-control-flow".to_owned(),
            status: FindingStatus::ManualReviewRequired,
            line: Some(1),
            message: ".envrc contains shell syntax errors; refusing automatic rewrite".to_owned(),
        });
        return Ok(());
    }

    // Complex custom shells (`use_flake_isolated`, `--impure`, custom
    // `CARGO_HOME` / `XDG_CACHE_HOME`) are always kept untouched and flagged as
    // `manual-review-required`.
    let complex_reasons = detect_complex_custom_shell(content);
    if !complex_reasons.is_empty() {
        for (line_no, reason) in complex_reasons {
            findings.push(MigrationFinding {
                relative_path: relative_path.to_path_buf(),
                rule_id: "envrc.complex-custom-shell".to_owned(),
                status: FindingStatus::ManualReviewRequired,
                line: Some(line_no),
                message: format!("complex custom .envrc uses {reason}; leaving untouched"),
            });
        }
        return Ok(());
    }

    // Walk the entire AST for ambiguous shell control flow / lists / pipelines
    // wrapping migration targets (catching both top-level and nested nodes).
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if CONTROL_FLOW_KINDS.contains(&node.kind()) {
            let slice = &content[node.byte_range()];
            if contains_migration_target_token(slice) {
                findings.push(MigrationFinding {
                    relative_path: relative_path.to_path_buf(),
                    rule_id: "envrc.ambiguous-shell-control-flow".to_owned(),
                    status: FindingStatus::ManualReviewRequired,
                    line: Some(node.start_position().row + 1),
                    message: format!(
                        "ambiguous shell control flow ({}) wraps offload-managed directives; refusing automatic rewrite",
                        node.kind()
                    ),
                });
                return Ok(());
            }
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }

    // Line-level safe rewrite over top-level simple commands.
    let has_hardcoded_rust_store = content
        .lines()
        .any(|line| is_hardcoded_rust_default_store_line(line.trim()));

    let mut out_lines: Vec<String> = Vec::new();
    let mut hunks: Vec<DigestBoundHunk> = Vec::new();
    let mut changed = false;

    for (idx, line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim();

        // Rule (a): redundant opencode-lsp watch_file / use flake
        if is_opencode_lsp_watch_file(trimmed) {
            changed = true;
            hunks.push(DigestBoundHunk {
                rule_id: "envrc.remove-opencode-lsp".to_owned(),
                description: "remove redundant nix-opencode-lsp watch_file".to_owned(),
                start_line: line_no,
                end_line: line_no,
                before_sha256: sha256_hex(line.as_bytes()),
                after_sha256: sha256_hex(b""),
            });
            continue;
        }
        if let Some(rewritten) = strip_opencode_lsp_from_mixed_watch_file(line) {
            changed = true;
            hunks.push(DigestBoundHunk {
                rule_id: "envrc.remove-opencode-lsp".to_owned(),
                description: "strip redundant nix-opencode-lsp entry from watch_file".to_owned(),
                start_line: line_no,
                end_line: line_no,
                before_sha256: sha256_hex(line.as_bytes()),
                after_sha256: sha256_hex(rewritten.as_bytes()),
            });
            out_lines.push(rewritten);
            continue;
        }
        if is_opencode_lsp_use_flake(trimmed) {
            changed = true;
            hunks.push(DigestBoundHunk {
                rule_id: "envrc.remove-opencode-lsp".to_owned(),
                description: "remove redundant harbor-rs#opencode-lsp use flake".to_owned(),
                start_line: line_no,
                end_line: line_no,
                before_sha256: sha256_hex(line.as_bytes()),
                after_sha256: sha256_hex(b""),
            });
            continue;
        }

        // Rule (b): host-starvation hacks (gated behind --allow-host-policy-retirement)
        if is_standalone_min_free_zero(trimmed) {
            if allow_host_policy_retirement {
                changed = true;
                hunks.push(DigestBoundHunk {
                    rule_id: "envrc.retire-min-free-zero".to_owned(),
                    description: "retire NIX_CONFIG=\"min-free = 0\" starvation override"
                        .to_owned(),
                    start_line: line_no,
                    end_line: line_no,
                    before_sha256: sha256_hex(line.as_bytes()),
                    after_sha256: sha256_hex(b""),
                });
                continue;
            }
            findings.push(MigrationFinding {
                relative_path: relative_path.to_path_buf(),
                rule_id: "envrc.retire-min-free-zero".to_owned(),
                status: FindingStatus::HostPolicyRetirementRequired,
                line: Some(line_no),
                message:
                    "NIX_CONFIG=\"min-free = 0\" requires --allow-host-policy-retirement to retire"
                        .to_owned(),
            });
            out_lines.push(line.to_owned());
            continue;
        }
        if let Some(rewritten) = strip_inline_min_free_zero_prefix(line) {
            if allow_host_policy_retirement {
                changed = true;
                hunks.push(DigestBoundHunk {
                    rule_id: "envrc.retire-min-free-zero".to_owned(),
                    description:
                        "strip inline NIX_CONFIG min-free = 0 prefix while preserving use flake"
                            .to_owned(),
                    start_line: line_no,
                    end_line: line_no,
                    before_sha256: sha256_hex(line.as_bytes()),
                    after_sha256: sha256_hex(rewritten.as_bytes()),
                });
                out_lines.push(rewritten);
                continue;
            }
            findings.push(MigrationFinding {
                relative_path: relative_path.to_path_buf(),
                rule_id: "envrc.retire-min-free-zero".to_owned(),
                status: FindingStatus::HostPolicyRetirementRequired,
                line: Some(line_no),
                message: "inline NIX_CONFIG min-free = 0 override requires --allow-host-policy-retirement to retire".to_owned(),
            });
            out_lines.push(line.to_owned());
            continue;
        }
        if is_hardcoded_rust_default_store_line(trimmed)
            || (has_hardcoded_rust_store && is_rustc_wrapper_empty_line(trimmed))
        {
            if allow_host_policy_retirement {
                changed = true;
                hunks.push(DigestBoundHunk {
                    rule_id: "envrc.retire-hardcoded-rust-store".to_owned(),
                    description:
                        "retire hardcoded /nix/store/...-rust-default-... / RUSTC_WRAPPER=\"\" starvation bypass"
                            .to_owned(),
                    start_line: line_no,
                    end_line: line_no,
                    before_sha256: sha256_hex(line.as_bytes()),
                    after_sha256: sha256_hex(b""),
                });
                continue;
            }
            findings.push(MigrationFinding {
                relative_path: relative_path.to_path_buf(),
                rule_id: "envrc.retire-hardcoded-rust-store".to_owned(),
                status: FindingStatus::HostPolicyRetirementRequired,
                line: Some(line_no),
                message: "hardcoded /nix/store/...-rust-default-... or RUSTC_WRAPPER=\"\" hack requires --allow-host-policy-retirement to retire".to_owned(),
            });
            out_lines.push(line.to_owned());
            continue;
        }

        out_lines.push(line.to_owned());
    }

    if changed {
        let mut after_content = out_lines.join("\n");
        if content.ends_with('\n') && !after_content.is_empty() {
            after_content.push('\n');
        }
        if after_content != content {
            edits.push(FileMigrationPlan {
                relative_path: relative_path.to_path_buf(),
                before_sha256: sha256_hex(content.as_bytes()),
                after_sha256: sha256_hex(after_content.as_bytes()),
                before_content: content.to_owned(),
                after_content,
                hunks,
            });
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Rule (c): Lossless .cargo/config[.toml] deduplication via toml_edit
// ---------------------------------------------------------------------------

const NATIVE_LINUX_TARGETS: &[&str] = &["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"];

fn table_is_effectively_empty(table: &dyn TableLike) -> bool {
    table.is_empty()
}

fn plan_cargo_config_migration(
    relative_path: &Path,
    content: &str,
    edits: &mut Vec<FileMigrationPlan>,
    findings: &mut Vec<MigrationFinding>,
) {
    let Ok(mut doc) = content.parse::<DocumentMut>() else {
        findings.push(MigrationFinding {
            relative_path: relative_path.to_path_buf(),
            rule_id: "cargo-config.parse-error".to_owned(),
            status: FindingStatus::ManualReviewRequired,
            line: Some(1),
            message: "failed to parse Cargo config as TOML; refusing automatic edit".to_owned(),
        });
        return;
    };

    let mut hunks = Vec::new();

    // 1. Deduplicate Harbor-managed [profile.dev] and [profile.dev.package."*"] stanzas.
    let mut profile_dev_removed = false;
    if let Some(profile_item) = doc.get_mut("profile")
        && let Some(profile_table) = profile_item.as_table_like_mut()
    {
        if let Some(dev_item) = profile_table.get_mut("dev")
            && let Some(dev_table) = dev_item.as_table_like_mut()
        {
            if dev_table.get("debug").and_then(Item::as_str) == Some("line-tables-only") {
                dev_table.remove("debug");
                profile_dev_removed = true;
            }
            if dev_table.get("split-debuginfo").and_then(Item::as_str) == Some("unpacked") {
                dev_table.remove("split-debuginfo");
                profile_dev_removed = true;
            }
            if let Some(pkg_item) = dev_table.get_mut("package")
                && let Some(pkg_table) = pkg_item.as_table_like_mut()
            {
                if let Some(wild_item) = pkg_table.get_mut("*")
                    && let Some(wild_table) = wild_item.as_table_like_mut()
                {
                    if wild_table.get("debug").and_then(Item::as_bool) == Some(false) {
                        wild_table.remove("debug");
                        profile_dev_removed = true;
                    }
                    if table_is_effectively_empty(wild_table) {
                        pkg_table.remove("*");
                    }
                }
                if table_is_effectively_empty(pkg_table) {
                    dev_table.remove("package");
                }
            }
            if table_is_effectively_empty(dev_table) {
                profile_table.remove("dev");
            }
        }
        if table_is_effectively_empty(profile_table) {
            doc.remove("profile");
        }
    }
    if profile_dev_removed {
        hunks.push(DigestBoundHunk {
            rule_id: "cargo-config.dedup-profile-dev".to_owned(),
            description:
                "remove duplicate Harbor-managed [profile.dev] debug/split-debuginfo stanza"
                    .to_owned(),
            start_line: 1,
            end_line: content.lines().count().max(1),
            before_sha256: sha256_hex(content.as_bytes()),
            after_sha256: String::new(),
        });
    }

    // 2. Remove recognized [build].jobs = 2 | 8 clamps.
    let mut jobs_removed: Option<i64> = None;
    if let Some(build_item) = doc.get_mut("build")
        && let Some(build_table) = build_item.as_table_like_mut()
    {
        if let Some(jobs) = build_table.get("jobs").and_then(Item::as_integer)
            && matches!(jobs, 2 | 8)
        {
            build_table.remove("jobs");
            jobs_removed = Some(jobs);
        }
        if table_is_effectively_empty(build_table) {
            doc.remove("build");
        }
    }
    if let Some(jobs) = jobs_removed {
        hunks.push(DigestBoundHunk {
            rule_id: "cargo-config.remove-build-jobs-clamp".to_owned(),
            description: format!(
                "remove recognized [build].jobs = {jobs} clamp superseded by host/Harbor defaults"
            ),
            start_line: 1,
            end_line: content.lines().count().max(1),
            before_sha256: sha256_hex(content.as_bytes()),
            after_sha256: String::new(),
        });
    }

    // 3. Remove native Linux `linker = "gcc"` clamp while preserving ALL
    //    semantic rustflags, WASM/Thumb/MSVC/Darwin/Android targets, aliases,
    //    and [patch.crates-io].
    let mut removed_linker_targets = Vec::new();
    if let Some(target_item) = doc.get_mut("target")
        && let Some(target_table) = target_item.as_table_like_mut()
    {
        let matching_keys: Vec<String> = target_table
            .iter()
            .filter(|&(k, _)| NATIVE_LINUX_TARGETS.contains(&k))
            .map(|(k, _)| k.to_owned())
            .collect();
        for key in matching_keys {
            if let Some(entry_item) = target_table.get_mut(&key)
                && let Some(entry_table) = entry_item.as_table_like_mut()
            {
                if entry_table.get("linker").and_then(Item::as_str) == Some("gcc") {
                    entry_table.remove("linker");
                    removed_linker_targets.push(key.clone());
                }
                if table_is_effectively_empty(entry_table) {
                    target_table.remove(&key);
                }
            }
        }
        if table_is_effectively_empty(target_table) {
            doc.remove("target");
        }
    }
    for target in removed_linker_targets {
        hunks.push(DigestBoundHunk {
            rule_id: "cargo-config.remove-native-gcc-linker".to_owned(),
            description: format!(
                "remove native [target.{target}].linker = \"gcc\" while preserving semantic rustflags"
            ),
            start_line: 1,
            end_line: content.lines().count().max(1),
            before_sha256: sha256_hex(content.as_bytes()),
            after_sha256: String::new(),
        });
    }

    if !hunks.is_empty() {
        let rendered = restore_leading_comment_header(content, &doc.to_string());
        let after_content = normalize_trailing_blank_lines(&rendered, content.ends_with('\n'));
        if after_content != content {
            let after_sha = sha256_hex(after_content.as_bytes());
            for hunk in &mut hunks {
                hunk.after_sha256.clone_from(&after_sha);
            }
            edits.push(FileMigrationPlan {
                relative_path: relative_path.to_path_buf(),
                before_sha256: sha256_hex(content.as_bytes()),
                after_sha256: after_sha,
                before_content: content.to_owned(),
                after_content,
                hunks,
            });
        }
    }
}

/// When `toml_edit` removes the very first table in a document, it also removes
/// the decor prefix attached to that table—which can hold a file-level leading
/// comment block separated from the table by a blank line. Restore such a
/// leading file-header comment block if `toml_edit` dropped it.
fn restore_leading_comment_header(original: &str, rendered: &str) -> String {
    let mut header_lines = Vec::new();
    let mut saw_comment = false;
    let mut saw_blank_after_comment = false;
    for line in original.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            saw_comment = true;
            header_lines.push(line);
        } else if trimmed.is_empty() {
            if saw_comment {
                saw_blank_after_comment = true;
            }
            header_lines.push(line);
        } else {
            break;
        }
    }
    if !saw_comment || !saw_blank_after_comment {
        return rendered.to_owned();
    }
    let first_comment = header_lines
        .iter()
        .find(|line| line.trim_start().starts_with('#'))
        .copied()
        .unwrap_or_default();
    if rendered.trim_start().starts_with(first_comment) {
        return rendered.to_owned();
    }
    let header = header_lines.join("\n");
    let header = header.trim_end_matches('\n');
    let body = rendered.trim_start_matches('\n');
    if body.is_empty() {
        header.to_owned()
    } else {
        format!("{header}\n\n{body}")
    }
}

fn normalize_trailing_blank_lines(text: &str, had_trailing_newline: bool) -> String {
    let mut trimmed = text.trim_end_matches('\n').to_owned();
    if trimmed.is_empty() {
        return String::new();
    }
    if had_trailing_newline {
        trimmed.push('\n');
    }
    trimmed
}

// ---------------------------------------------------------------------------
// Rule (d): flake.nix stale nixConfig cache key retirement via rnix
// ---------------------------------------------------------------------------

const STALE_CACHE_ATTRS: &[&str] = &[
    "extra-substituters",
    "substituters",
    "extra-trusted-public-keys",
    "trusted-public-keys",
];

fn is_stale_substituter(value: &str) -> bool {
    let trimmed = value.trim_end_matches('/');
    matches!(
        trimmed,
        "https://attic.candee.baby/harbor-macos-sdk"
            | "https://attic.candee.baby/canix"
            | "https://attic.candee.baby/syndb"
            | "https://cache.tartanoglu.com/harbor-macos-sdk"
            | "https://cache.tartanoglu.com/canix"
            | "https://cache.tartanoglu.com/syndb"
    )
}

fn is_stale_trusted_public_key(value: &str) -> bool {
    value.starts_with("harbor-macos-sdk:")
        || value.starts_with("canix:")
        || value.starts_with("syndb:")
        || value.ends_with(":PLACEHOLDER")
}

fn nix_string_literal(expr: &Expr) -> Option<String> {
    let Expr::Str(s) = expr else {
        return None;
    };
    let raw = s.to_string();
    if raw.contains("${") {
        return None;
    }
    raw.strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .map(str::to_owned)
}

fn ast_range(node: &impl rnix::ast::AstNode) -> Range<usize> {
    let tr = node.syntax().text_range();
    usize::from(tr.start())..usize::from(tr.end())
}

fn nix_list_string_literals(expr: &Expr) -> Option<Vec<(String, Range<usize>)>> {
    let Expr::List(list) = expr else {
        return None;
    };
    let mut out = Vec::new();
    for item in list.items() {
        let value = nix_string_literal(&item)?;
        out.push((value, ast_range(&item)));
    }
    Some(out)
}

fn line_number_at(source: &str, byte_offset: usize) -> usize {
    source[..byte_offset.min(source.len())]
        .bytes()
        .filter(|&b| b == b'\n')
        .count()
        + 1
}

fn expand_to_full_line_span(
    source: &str,
    range: Range<usize>,
    collapse_trailing_blank: bool,
) -> Range<usize> {
    let line_start = source[..range.start].rfind('\n').map_or(0, |nl| nl + 1);
    let owns_line_prefix = source[line_start..range.start].trim().is_empty();
    let start = if owns_line_prefix {
        line_start
    } else {
        range.start
    };
    let mut end = range.end;
    if owns_line_prefix
        && let Some(rel_nl) = source[end..].find('\n')
        && source[end..end + rel_nl].trim().is_empty()
    {
        end += rel_nl + 1;
        if collapse_trailing_blank && source[end..].starts_with('\n') {
            end += 1;
        }
    }
    start..end
}

fn find_nix_config_binding(root: &rnix::Root) -> Option<(rnix::ast::AttrpathValue, AttrSet)> {
    let expr = root.expr()?;
    let Expr::AttrSet(top_set) = expr else {
        return None;
    };
    for entry in top_set.entries() {
        let Entry::AttrpathValue(binding) = entry else {
            continue;
        };
        let Some(attrpath) = binding.attrpath() else {
            continue;
        };
        let names: Vec<String> = attrpath
            .attrs()
            .filter_map(|attr| match attr {
                Attr::Ident(ident) => Some(ident.to_string()),
                _ => None,
            })
            .collect();
        if names.as_slice() == ["nixConfig"]
            && let Some(Expr::AttrSet(nix_cfg_set)) = binding.value()
        {
            return Some((binding, nix_cfg_set));
        }
    }
    None
}

fn plan_flake_nix_config_migration(
    relative_path: &Path,
    content: &str,
    allow_host_policy_retirement: bool,
    edits: &mut Vec<FileMigrationPlan>,
    findings: &mut Vec<MigrationFinding>,
) -> Result<()> {
    let parsed = rnix::Root::parse(content);
    if !parsed.errors().is_empty() {
        findings.push(MigrationFinding {
            relative_path: relative_path.to_path_buf(),
            rule_id: "flake.nix-parse-error".to_owned(),
            status: FindingStatus::ManualReviewRequired,
            line: Some(1),
            message: "flake.nix has Nix syntax errors; refusing automatic nixConfig edit"
                .to_owned(),
        });
        return Ok(());
    }
    let root = parsed.tree();
    let Some((nix_config_binding, nix_config_set)) = find_nix_config_binding(&root) else {
        return Ok(());
    };

    let mut total_entries = 0usize;
    let mut non_cache_entries = 0usize;
    let mut stale_entries_found: Vec<(String, usize, String)> = Vec::new();
    let mut cache_attr_rewrites: Vec<(Range<usize>, Option<String>, usize, String)> = Vec::new();
    let mut fully_removed_cache_attrs = 0usize;

    for entry in nix_config_set.entries() {
        total_entries += 1;
        let Entry::AttrpathValue(binding) = entry else {
            non_cache_entries += 1;
            continue;
        };
        let Some(attrpath) = binding.attrpath() else {
            non_cache_entries += 1;
            continue;
        };
        let attr_name = attrpath.to_string().trim_matches('"').to_owned();
        if !STALE_CACHE_ATTRS.contains(&attr_name.as_str()) {
            non_cache_entries += 1;
            continue;
        }
        let Some(val_expr) = binding.value() else {
            non_cache_entries += 1;
            continue;
        };
        let (is_string_attr, items): (bool, Vec<String>) =
            if let Some(list_items) = nix_list_string_literals(&val_expr) {
                (false, list_items.into_iter().map(|(s, _)| s).collect())
            } else if let Some(single) = nix_string_literal(&val_expr) {
                (true, single.split_whitespace().map(str::to_owned).collect())
            } else {
                non_cache_entries += 1;
                continue;
            };

        let is_key_attr = attr_name.contains("trusted-public-keys");
        let mut kept: Vec<String> = Vec::new();
        let mut stale_in_attr: Vec<String> = Vec::new();
        for literal in &items {
            let stale = if is_key_attr {
                is_stale_trusted_public_key(literal)
            } else {
                is_stale_substituter(literal)
            };
            if stale {
                stale_in_attr.push(literal.clone());
            } else {
                kept.push(literal.clone());
            }
        }
        // If the only remaining trusted key alongside a retired Canix key is
        // standard cache.nixos.org-1 (or cache.nixos.org for substituters),
        // retire that redundant default entry too.
        if !stale_in_attr.is_empty()
            && ((is_key_attr && kept.iter().all(|k| k.starts_with("cache.nixos.org-1:")))
                || (!is_key_attr
                    && kept
                        .iter()
                        .all(|s| s.trim_end_matches('/') == "https://cache.nixos.org")))
        {
            kept.clear();
        }
        if stale_in_attr.is_empty() {
            continue;
        }

        let binding_range = ast_range(&binding);
        let start_byte = binding_range.start;
        let line_no = line_number_at(content, start_byte);
        for s in &stale_in_attr {
            stale_entries_found.push((attr_name.clone(), line_no, s.clone()));
        }

        if kept.is_empty() {
            fully_removed_cache_attrs += 1;
            let span = expand_to_full_line_span(content, binding_range, false);
            cache_attr_rewrites.push((
                span,
                None,
                line_no,
                format!(
                    "remove stale nixConfig.{attr_name} ({})",
                    stale_in_attr.join(", ")
                ),
            ));
        } else {
            let val_range = ast_range(&val_expr);
            let replacement = if is_string_attr {
                format!("\"{}\"", kept.join(" ").replace('"', "\\\""))
            } else {
                format!(
                    "[{}]",
                    kept.iter()
                        .map(|item| format!("\"{}\"", item.replace('"', "\\\"")))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            };
            cache_attr_rewrites.push((
                val_range,
                Some(replacement),
                line_no,
                format!(
                    "prune stale entries from nixConfig.{attr_name} ({})",
                    stale_in_attr.join(", ")
                ),
            ));
        }
    }

    if stale_entries_found.is_empty() {
        return Ok(());
    }

    if !allow_host_policy_retirement {
        for (attr_name, line_no, value) in stale_entries_found {
            findings.push(MigrationFinding {
                relative_path: relative_path.to_path_buf(),
                rule_id: "flake.retire-stale-nix-config".to_owned(),
                status: FindingStatus::HostPolicyRetirementRequired,
                line: Some(line_no),
                message: format!(
                    "stale project flake.nix nixConfig.{attr_name} entry `{value}` requires --allow-host-policy-retirement to confirm host runtime trust substitution"
                ),
            });
        }
        return Ok(());
    }

    let mut after_content = content.to_owned();
    let mut hunks = Vec::new();
    let remove_whole_nix_config =
        non_cache_entries == 0 && fully_removed_cache_attrs == total_entries;

    if remove_whole_nix_config {
        let span = expand_to_full_line_span(content, ast_range(&nix_config_binding), true);
        let start_line = line_number_at(content, span.start);
        let end_line = line_number_at(content, span.end.saturating_sub(1));
        let removed_slice = &content[span.clone()];
        let stale_summary: BTreeSet<&str> = stale_entries_found
            .iter()
            .map(|(_, _, val)| val.as_str())
            .collect();
        after_content.replace_range(span, "");
        hunks.push(DigestBoundHunk {
            rule_id: "flake.retire-stale-nix-config".to_owned(),
            description: format!(
                "retire stale flake.nix nixConfig block ({})",
                stale_summary.into_iter().collect::<Vec<_>>().join(", ")
            ),
            start_line,
            end_line,
            before_sha256: sha256_hex(removed_slice.as_bytes()),
            after_sha256: sha256_hex(b""),
        });
    } else {
        // Apply byte-range replacements from back to front so offsets stay valid.
        cache_attr_rewrites.sort_by_key(|a| std::cmp::Reverse(a.0.start));
        for (span, replacement, line_no, description) in cache_attr_rewrites {
            let before_slice = &content[span.clone()];
            let after_slice = replacement.as_deref().unwrap_or("");
            after_content.replace_range(span, after_slice);
            hunks.push(DigestBoundHunk {
                rule_id: "flake.retire-stale-nix-config".to_owned(),
                description,
                start_line: line_no,
                end_line: line_no,
                before_sha256: sha256_hex(before_slice.as_bytes()),
                after_sha256: sha256_hex(after_slice.as_bytes()),
            });
        }
    }

    // Re-parse the edited flake.nix to guarantee valid Nix syntax before accepting.
    let reparsed = rnix::Root::parse(&after_content);
    ensure!(
        reparsed.errors().is_empty(),
        "internal error: flake.nix nixConfig rewrite produced invalid Nix syntax"
    );

    if after_content != content {
        edits.push(FileMigrationPlan {
            relative_path: relative_path.to_path_buf(),
            before_sha256: sha256_hex(content.as_bytes()),
            after_sha256: sha256_hex(after_content.as_bytes()),
            before_content: content.to_owned(),
            after_content,
            hunks,
        });
    }

    Ok(())
}
