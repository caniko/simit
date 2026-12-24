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
use rnix::ast::{Attr, AttrSet, BinOpKind, Entry, Expr, HasEntry};
use serde::{Deserialize, Serialize};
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

    pub fn has_symlink_boundary_refusal(&self) -> bool {
        self.findings
            .iter()
            .any(|f| f.rule_id == "offload.symlink-boundary")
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
        if command.diff && !command.json {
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
        if plan.has_symlink_boundary_refusal() {
            return Err(OffloadMigrateExit::new(
                1,
                "offload migrate refused symlinked path escaping repository boundary",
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
enum RepoTargetFile {
    Missing,
    SymlinkRefused,
    Regular(PathBuf),
}

/// Verify that every component of `relative_path` under `repo_root` is a
/// non-symlink directory/regular file whose canonical path stays strictly
/// inside `canonicalize(repo_root)`.
fn inspect_repo_contained_file(repo_root: &Path, relative_path: &Path) -> Result<RepoTargetFile> {
    let canonical_root = fs::canonicalize(repo_root)
        .with_context(|| format!("canonicalizing repo root {}", repo_root.display()))?;
    let mut cursor = repo_root.to_path_buf();
    for component in relative_path.components() {
        match component {
            std::path::Component::Normal(part) => {
                cursor.push(part);
                match fs::symlink_metadata(&cursor) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Ok(RepoTargetFile::SymlinkRefused);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(RepoTargetFile::Missing);
                    }
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!("inspecting metadata for {}", cursor.display())
                        });
                    }
                }
            }
            _ => {
                return Ok(RepoTargetFile::SymlinkRefused);
            }
        }
    }
    let meta = fs::symlink_metadata(&cursor)
        .with_context(|| format!("inspecting metadata for {}", cursor.display()))?;
    if !meta.file_type().is_file() {
        return Ok(RepoTargetFile::Missing);
    }
    let canonical_target = fs::canonicalize(&cursor)
        .with_context(|| format!("canonicalizing target {}", cursor.display()))?;
    if !canonical_target.starts_with(&canonical_root) {
        return Ok(RepoTargetFile::SymlinkRefused);
    }
    Ok(RepoTargetFile::Regular(canonical_target))
}

fn ensure_repo_contained_regular_file(repo_root: &Path, relative_path: &Path) -> Result<PathBuf> {
    match inspect_repo_contained_file(repo_root, relative_path)? {
        RepoTargetFile::Regular(path) => Ok(path),
        RepoTargetFile::SymlinkRefused => bail!(
            "refusing to edit {}: target or parent directory is a symlink or escapes repository root {}",
            relative_path.display(),
            repo_root.display()
        ),
        RepoTargetFile::Missing => bail!(
            "target file {} no longer exists inside {}",
            relative_path.display(),
            repo_root.display()
        ),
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

    // Inspect flake.nix first (also informs Harbor replacement verification for .cargo/config).
    let flake_rel = PathBuf::from("flake.nix");
    let flake_content = match inspect_repo_contained_file(&repo_root, &flake_rel)? {
        RepoTargetFile::Regular(path) => {
            Some(fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?)
        }
        RepoTargetFile::SymlinkRefused => {
            findings.push(MigrationFinding {
                relative_path: flake_rel.clone(),
                rule_id: "offload.symlink-boundary".to_owned(),
                status: FindingStatus::ManualReviewRequired,
                line: None,
                message:
                    "refusing automatic edit: flake.nix is a symlink or escapes repository root"
                        .to_owned(),
            });
            None
        }
        RepoTargetFile::Missing => None,
    };
    // (a) & (b): .envrc hygiene
    let envrc_rel = PathBuf::from(".envrc");
    let selected_shell = match inspect_repo_contained_file(&repo_root, &envrc_rel)? {
        RepoTargetFile::Regular(path) => {
            let content =
                fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            plan_envrc_migration(
                &envrc_rel,
                &content,
                allow_host_policy_retirement,
                &mut edits,
                &mut findings,
            )?
        }
        RepoTargetFile::SymlinkRefused => {
            findings.push(MigrationFinding {
                relative_path: envrc_rel,
                rule_id: "offload.symlink-boundary".to_owned(),
                status: FindingStatus::ManualReviewRequired,
                line: None,
                message: "refusing automatic edit: .envrc is a symlink or escapes repository root"
                    .to_owned(),
            });
            None
        }
        // Only a missing .envrc leaves the local default shell implicit.
        RepoTargetFile::Missing => Some("default".to_owned()),
    };

    let mut cargo_policy = detect_cargo_replacement_policy(
        flake_content.as_deref(),
        selected_shell.as_deref(),
        allow_host_policy_retirement,
    );
    // Cargo prefers the extensionless file. Never rewrite a shadowed config.
    for candidate in [".cargo/config", ".cargo/config.toml"] {
        let rel = PathBuf::from(candidate);
        match inspect_repo_contained_file(&repo_root, &rel)? {
            RepoTargetFile::Regular(path) => {
                let content = fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?;
                if let Some(report) = project_config(&repo_root)? {
                    report.constrain(&repo_root, &rel, &content, &mut cargo_policy)?;
                }
                plan_cargo_config_migration(
                    &rel,
                    &content,
                    &cargo_policy,
                    &mut edits,
                    &mut findings,
                );
                break;
            }
            RepoTargetFile::SymlinkRefused => {
                findings.push(MigrationFinding {
                    relative_path: rel,
                    rule_id: "offload.symlink-boundary".to_owned(),
                    status: FindingStatus::ManualReviewRequired,
                    line: None,
                    message: "refusing automatic edit: Cargo config path or parent directory is a symlink or escapes repository root"
                        .to_owned(),
                });
                break;
            }
            RepoTargetFile::Missing => {}
        }
    }

    // (d): flake.nix stale nixConfig cache keys
    if let Some(content) = &flake_content {
        plan_flake_nix_config_migration(
            &flake_rel,
            content,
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
/// every target stays inside the repository root without symlinks, and every
/// target file still matches its planned `before_sha256` digest.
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
    if plan.has_symlink_boundary_refusal() {
        bail!(
            "refusing offload migrate --apply: symlinked path crosses or risks escaping repository boundary"
        );
    }

    // Verify containment (no symlink escape) and all digests before mutating any file.
    let mut resolved_targets = Vec::with_capacity(plan.edits.len());
    for edit in &plan.edits {
        let full = ensure_repo_contained_regular_file(&plan.repo_root, &edit.relative_path)?;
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
        resolved_targets.push(full);
    }

    // Apply atomically via sibling temp file + rename.
    for (edit, full) in plan.edits.iter().zip(resolved_targets) {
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

enum WatchFileAction {
    None,
    DeleteLine,
    RewriteLine(String),
    ManualReview(&'static str),
}

enum CommandArgs<'a> {
    Simple(Vec<tree_sitter::Node<'a>>),
    Complex,
}

fn collect_simple_command_args(node: tree_sitter::Node<'_>) -> CommandArgs<'_> {
    let Some(name_node) = node.child_by_field_name("name") else {
        return CommandArgs::Complex;
    };
    let mut args = Vec::new();
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.id() == name_node.id() || child.kind() == "comment" {
            continue;
        }
        if child.start_byte() < name_node.start_byte() {
            return CommandArgs::Complex;
        }
        if matches!(
            child.kind(),
            "file_redirect" | "heredoc_redirect" | "herestring_redirect"
        ) {
            return CommandArgs::Complex;
        }
        args.push(child);
    }
    CommandArgs::Simple(args)
}

fn node_has_shell_expansion(node: tree_sitter::Node<'_>) -> bool {
    if matches!(
        node.kind(),
        "simple_expansion"
            | "expansion"
            | "command_substitution"
            | "process_substitution"
            | "arithmetic_expansion"
    ) {
        return true;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if node_has_shell_expansion(child) {
            return true;
        }
    }
    false
}

fn bash_literal_arg_value(content: &str, node: tree_sitter::Node<'_>) -> Option<String> {
    if node_has_shell_expansion(node) {
        return None;
    }
    let text = node.utf8_text(content.as_bytes()).ok()?;
    match node.kind() {
        "word" => Some(text.to_owned()),
        "raw_string" => text
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
            .map(str::to_owned),
        "string" => text
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .map(str::to_owned),
        "concatenation" => {
            let mut out = String::new();
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                out.push_str(&bash_literal_arg_value(content, child)?);
            }
            Some(out)
        }
        _ => None,
    }
}

fn is_opencode_lsp_watch_path(path: &str) -> bool {
    path.contains("../nix-opencode-lsp/") || path.ends_with("/nix-opencode-lsp/lib/default.nix")
}

fn classify_watch_file_node(
    raw_line: &str,
    content: &str,
    node: tree_sitter::Node<'_>,
) -> WatchFileAction {
    let node_text = node.utf8_text(content.as_bytes()).unwrap_or("");
    if !node_text.contains("nix-opencode-lsp") {
        return WatchFileAction::None;
    }
    let CommandArgs::Simple(args) = collect_simple_command_args(node) else {
        return WatchFileAction::ManualReview(
            "watch_file referencing nix-opencode-lsp uses prefixes or redirections; review manually",
        );
    };
    if args.is_empty() {
        return WatchFileAction::None;
    }
    let mut has_lsp = false;
    let mut kept_raw: Vec<&str> = Vec::new();
    for arg in args {
        let Ok(raw_arg) = arg.utf8_text(content.as_bytes()) else {
            return WatchFileAction::ManualReview(
                "watch_file referencing nix-opencode-lsp has unreadable argument; review manually",
            );
        };
        match bash_literal_arg_value(content, arg) {
            Some(literal) if is_opencode_lsp_watch_path(&literal) => {
                has_lsp = true;
            }
            None if raw_arg.contains("nix-opencode-lsp") => {
                return WatchFileAction::ManualReview(
                    "watch_file referencing nix-opencode-lsp uses shell expansion or complex quoting; review manually",
                );
            }
            Some(_) | None => {
                kept_raw.push(raw_arg);
            }
        }
    }
    if !has_lsp {
        return WatchFileAction::None;
    }
    if kept_raw.is_empty() || kept_raw.iter().all(|arg| *arg == "--") {
        return WatchFileAction::DeleteLine;
    }
    let indent_len = raw_line.len() - raw_line.trim_start().len();
    let indent = &raw_line[..indent_len];
    WatchFileAction::RewriteLine(format!("{indent}watch_file {}", kept_raw.join(" ")))
}

fn use_flake_target(content: &str, node: tree_sitter::Node<'_>) -> Option<String> {
    let name = node.child_by_field_name("name")?;
    let mut cursor = node.walk();
    // `use flake TARGET ...`: an override input is never the selected flake.
    let target = node
        .named_children(&mut cursor)
        .filter(|child| child.start_byte() >= name.end_byte() && child.kind() != "comment")
        .nth(1)?;
    bash_literal_arg_value(content, target)
}

fn is_opencode_lsp_use_flake(target: &str) -> bool {
    let Some((source, "opencode-lsp" | "rust-opencode-lsp")) = target.split_once('#') else {
        return false;
    };
    let source = source.split_once('?').map_or(source, |(url, _)| url);
    matches!(
        source,
        "github:caniko/harbor-rs"
            | "github:caniko/harbor"
            | "git+https://github.com/caniko/harbor-rs.git"
            | "git+https://github.com/caniko/harbor.git"
    )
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

enum RustStoreLineAction {
    None,
    DeleteLine,
    RewriteLine(String),
    ManualReview(&'static str),
}

fn is_rust_default_store_segment(segment: &str) -> bool {
    let clean = segment.trim_matches(['"', '\'']);
    clean.starts_with("/nix/store/") && clean.contains("-rust-default-")
}

enum SingleRustAssignmentAction {
    Unchanged,
    Remove,
    Rewrite(String),
    ManualReview(&'static str),
}

fn classify_single_rust_store_assignment(
    content: &str,
    node: tree_sitter::Node<'_>,
) -> SingleRustAssignmentAction {
    let Some(name_node) = node.child_by_field_name("name") else {
        return SingleRustAssignmentAction::Unchanged;
    };
    let Ok(var_name) = name_node.utf8_text(content.as_bytes()) else {
        return SingleRustAssignmentAction::Unchanged;
    };
    let Some(value_node) = node.child_by_field_name("value") else {
        return SingleRustAssignmentAction::Unchanged;
    };
    let Ok(rhs) = value_node.utf8_text(content.as_bytes()) else {
        return SingleRustAssignmentAction::Unchanged;
    };
    if !(rhs.contains("/nix/store/") && rhs.contains("-rust-default-")) {
        return SingleRustAssignmentAction::Unchanged;
    }
    if var_name == "RUSTC" || var_name == "RUSTDOC" {
        if bash_literal_arg_value(content, value_node)
            .is_some_and(|literal| is_rust_default_store_segment(&literal))
        {
            return SingleRustAssignmentAction::Remove;
        }
        return SingleRustAssignmentAction::ManualReview(
            "RUSTC/RUSTDOC assignment references rust-default store path in complex form; review manually",
        );
    }
    if var_name == "PATH" {
        let rhs = rhs.trim();
        if rhs.contains("$(") || rhs.contains('`') {
            return SingleRustAssignmentAction::ManualReview(
                "PATH assignment with hardcoded rust-default store path uses command substitution; review manually",
            );
        }
        let (quote, inner) = if let Some(s) =
            rhs.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
        {
            ("\"", s)
        } else if let Some(s) = rhs.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
            ("'", s)
        } else if !rhs.contains(['"', '\'', ' ', '\t']) {
            ("", rhs)
        } else {
            return SingleRustAssignmentAction::ManualReview(
                "PATH assignment with hardcoded rust-default store path uses complex quoting; review manually",
            );
        };
        let segments: Vec<&str> = inner.split(':').collect();
        let mut removed_any = false;
        let mut kept: Vec<&str> = Vec::new();
        for seg in segments {
            if is_rust_default_store_segment(seg) {
                removed_any = true;
            } else {
                kept.push(seg);
            }
        }
        if !removed_any {
            return SingleRustAssignmentAction::ManualReview(
                "PATH assignment references rust-default store path in non-standard form; review manually",
            );
        }
        let only_path_ref = kept
            .iter()
            .all(|seg| seg.is_empty() || *seg == "$PATH" || *seg == "${PATH}");
        if only_path_ref {
            return SingleRustAssignmentAction::Remove;
        }
        let new_value = kept.join(":");
        return SingleRustAssignmentAction::Rewrite(format!("PATH={quote}{new_value}{quote}"));
    }
    SingleRustAssignmentAction::Unchanged
}

fn classify_rust_default_store_node(
    raw_line: &str,
    content: &str,
    node: tree_sitter::Node<'_>,
) -> RustStoreLineAction {
    let node_text = node.utf8_text(content.as_bytes()).unwrap_or("");
    if !(node_text.contains("/nix/store/") && node_text.contains("-rust-default-")) {
        return RustStoreLineAction::None;
    }
    let indent_len = raw_line.len() - raw_line.trim_start().len();
    let indent = &raw_line[..indent_len];
    match node.kind() {
        "command" => {
            let CommandArgs::Simple(args) = collect_simple_command_args(node) else {
                return RustStoreLineAction::ManualReview(
                    "PATH_add with hardcoded rust-default store path uses prefixes or redirections; review manually",
                );
            };
            if args.len() == 1
                && bash_literal_arg_value(content, args[0])
                    .is_some_and(|literal| is_rust_default_store_segment(&literal))
            {
                RustStoreLineAction::DeleteLine
            } else {
                RustStoreLineAction::ManualReview(
                    "PATH_add contains both hardcoded rust-default store path and additional entries; review manually",
                )
            }
        }
        "variable_assignment" => match classify_single_rust_store_assignment(content, node) {
            SingleRustAssignmentAction::Unchanged => RustStoreLineAction::None,
            SingleRustAssignmentAction::Remove => RustStoreLineAction::DeleteLine,
            SingleRustAssignmentAction::Rewrite(rewritten) => {
                RustStoreLineAction::RewriteLine(format!("{indent}{rewritten}"))
            }
            SingleRustAssignmentAction::ManualReview(reason) => {
                RustStoreLineAction::ManualReview(reason)
            }
        },
        "declaration_command" => {
            let trimmed_node = node_text.trim_start();
            if !(trimmed_node.starts_with("export ") || trimmed_node.starts_with("export\t")) {
                return RustStoreLineAction::ManualReview(
                    "declaration with hardcoded rust-default store path uses non-export keyword; review manually",
                );
            }
            let mut modified = false;
            let mut kept_items: Vec<String> = Vec::new();
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() == "comment" {
                    continue;
                }
                if child.kind() == "variable_assignment" {
                    match classify_single_rust_store_assignment(content, child) {
                        SingleRustAssignmentAction::Unchanged => {
                            let Ok(text) = child.utf8_text(content.as_bytes()) else {
                                return RustStoreLineAction::ManualReview(
                                    "export declaration with hardcoded rust-default store path has unreadable assignment; review manually",
                                );
                            };
                            kept_items.push(text.to_owned());
                        }
                        SingleRustAssignmentAction::Remove => {
                            modified = true;
                        }
                        SingleRustAssignmentAction::Rewrite(rewritten) => {
                            modified = true;
                            kept_items.push(rewritten);
                        }
                        SingleRustAssignmentAction::ManualReview(reason) => {
                            return RustStoreLineAction::ManualReview(reason);
                        }
                    }
                } else if matches!(child.kind(), "variable_name" | "word") {
                    let Ok(text) = child.utf8_text(content.as_bytes()) else {
                        return RustStoreLineAction::ManualReview(
                            "export declaration with hardcoded rust-default store path has unreadable argument; review manually",
                        );
                    };
                    if text.starts_with('-') {
                        return RustStoreLineAction::ManualReview(
                            "export declaration with hardcoded rust-default store path uses option flags; review manually",
                        );
                    }
                    kept_items.push(text.to_owned());
                } else {
                    return RustStoreLineAction::ManualReview(
                        "export declaration with hardcoded rust-default store path uses complex syntax; review manually",
                    );
                }
            }
            if !modified {
                return RustStoreLineAction::None;
            }
            // Apply all paired policy retirements to this declaration now.
            // Otherwise a rewrite can expose a new standalone match next run.
            kept_items.retain(|item| {
                !is_standalone_min_free_zero(item) && !is_rustc_wrapper_empty_line(item)
            });
            if kept_items.is_empty() {
                RustStoreLineAction::DeleteLine
            } else {
                RustStoreLineAction::RewriteLine(format!("{indent}export {}", kept_items.join(" ")))
            }
        }
        _ => RustStoreLineAction::None,
    }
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

/// Strip tree-sitter-bash `comment` node byte spans from `content` while
/// preserving line boundaries so matchers inspect only executable shell syntax.
fn strip_bash_comments_preserving_lines(content: &str, root: tree_sitter::Node<'_>) -> String {
    let mut comment_ranges: Vec<Range<usize>> = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "comment" {
            comment_ranges.push(node.byte_range());
            continue;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
    if comment_ranges.is_empty() {
        return content.to_owned();
    }
    comment_ranges.sort_by_key(|r| r.start);
    let mut masked = content.as_bytes().to_vec();
    for range in comment_ranges {
        let end = range.end.min(masked.len());
        for byte in &mut masked[range.start..end] {
            if *byte != b'\n' && *byte != b'\r' {
                *byte = b' ';
            }
        }
    }
    String::from_utf8(masked).unwrap_or_else(|_| content.to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnvrcTopLevelStmt {
    WatchFile,
    UseFlake,
    OtherUse,
    HarborLsp,
    PathAdd,
    Assignment,
    OtherCommand,
}

/// Classify each 0-indexed `.envrc` line by its exact top-level single-line
/// executable shell statement. Lines inside heredocs, multiline quoted
/// literals, compound control flow, or multi-statement lines (`a; b`) map to
/// `None` so line-based matchers can never rewrite literal data or split a
/// multi-statement construct.
fn classify_envrc_top_level_rows<'a>(
    content: &str,
    root: tree_sitter::Node<'a>,
    num_lines: usize,
) -> Vec<Option<(EnvrcTopLevelStmt, tree_sitter::Node<'a>)>> {
    let mut row_counts = vec![0usize; num_lines];
    let mut row_nodes = vec![None; num_lines];
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        if child.kind() == "comment" {
            continue;
        }
        let range = child.byte_range();
        if range.start >= content.len() {
            continue;
        }
        let span = &content[range.start..range.end.min(content.len())];
        let trimmed_span = span.trim_end_matches(['\r', '\n']);
        let start_row = child.start_position().row;
        let end_row = start_row + trimmed_span.bytes().filter(|&b| b == b'\n').count();
        if num_lines > 0 && start_row < num_lines {
            for count in &mut row_counts[start_row..=end_row.min(num_lines - 1)] {
                *count += 1;
            }
        }
        if start_row != end_row || start_row >= num_lines {
            continue;
        }
        row_nodes[start_row] = match child.kind() {
            "command" => classify_bash_command(content, child).map(|kind| (kind, child)),
            "declaration_command" | "variable_assignment" => {
                Some((EnvrcTopLevelStmt::Assignment, child))
            }
            _ => None,
        };
    }
    for (row, count) in row_counts.into_iter().enumerate() {
        if count != 1 {
            row_nodes[row] = None;
        }
    }
    row_nodes
}

fn classify_bash_command(content: &str, node: tree_sitter::Node<'_>) -> Option<EnvrcTopLevelStmt> {
    let name_node = node.child_by_field_name("name")?;
    let name = name_node.utf8_text(content.as_bytes()).ok()?;
    match name {
        "watch_file" => Some(EnvrcTopLevelStmt::WatchFile),
        "PATH_add" => Some(EnvrcTopLevelStmt::PathAdd),
        "use" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.start_byte() >= name_node.end_byte() && child.kind() != "comment" {
                    let arg = child.utf8_text(content.as_bytes()).ok()?;
                    if arg == "flake" {
                        if use_flake_target(content, node)
                            .is_some_and(|target| is_opencode_lsp_use_flake(&target))
                        {
                            return Some(EnvrcTopLevelStmt::HarborLsp);
                        }
                        return Some(EnvrcTopLevelStmt::UseFlake);
                    }
                    break;
                }
            }
            Some(EnvrcTopLevelStmt::OtherUse)
        }
        name if name.starts_with("use_") => Some(EnvrcTopLevelStmt::OtherUse),
        _ => Some(EnvrcTopLevelStmt::OtherCommand),
    }
}

/// An existing .envrc must select one unambiguous local flake shell.
fn selected_shell_from_envrc(
    content: &str,
    code_lines: &[&str],
    rows: &[Option<(EnvrcTopLevelStmt, tree_sitter::Node<'_>)>],
) -> Option<String> {
    let mut selected = None;
    for (line, &entry) in code_lines.iter().zip(rows) {
        let node = match entry {
            Some((EnvrcTopLevelStmt::UseFlake, node)) => node,
            Some((EnvrcTopLevelStmt::OtherUse, _)) => return None,
            None if !line.trim().is_empty() => return None,
            _ => continue,
        };
        let target = use_flake_target(content, node)?;
        let (base, fragment) = target.split_once('#').unwrap_or((&target, "default"));
        if selected.is_some() || !matches!(base, "." | "./" | "path:." | "path:./") {
            return None;
        }
        selected = Some(fragment.to_owned());
    }
    selected
}

fn plan_envrc_migration(
    relative_path: &Path,
    content: &str,
    allow_host_policy_retirement: bool,
    edits: &mut Vec<FileMigrationPlan>,
    findings: &mut Vec<MigrationFinding>,
) -> Result<Option<String>> {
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
        return Ok(None);
    }

    let code_only = strip_bash_comments_preserving_lines(content, root);

    // Run BOTH ambiguous control-flow AST check and complex custom shell check
    // before returning so complex-shell detection can never hide mandatory
    // control-flow refusal across the rest of the repository.
    let mut has_ambiguous_cf = false;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if CONTROL_FLOW_KINDS.contains(&node.kind()) {
            let slice = &code_only[node.byte_range()];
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
                has_ambiguous_cf = true;
                break;
            }
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }

    // Complex custom shells (`use_flake_isolated`, `--impure`, custom
    // `CARGO_HOME` / `XDG_CACHE_HOME`) are always kept untouched and flagged as
    // `manual-review-required`.
    let complex_reasons = detect_complex_custom_shell(&code_only);
    for (line_no, reason) in &complex_reasons {
        findings.push(MigrationFinding {
            relative_path: relative_path.to_path_buf(),
            rule_id: "envrc.complex-custom-shell".to_owned(),
            status: FindingStatus::ManualReviewRequired,
            line: Some(*line_no),
            message: format!("complex custom .envrc uses {reason}; leaving untouched"),
        });
    }
    if has_ambiguous_cf || !complex_reasons.is_empty() {
        return Ok(None);
    }

    let raw_lines: Vec<&str> = content.lines().collect();
    let code_lines: Vec<&str> = code_only.lines().collect();
    let row_nodes = classify_envrc_top_level_rows(content, root, raw_lines.len());

    // Only remove `watch_file ../nix-opencode-lsp/...` when a redundant
    // `use flake ...#opencode-lsp` line is also being retired and no kept
    // `use flake` directive still overrides `nix-opencode-lsp`.
    let has_redundant_lsp_use_flake = row_nodes
        .iter()
        .flatten()
        .any(|(kind, _)| *kind == EnvrcTopLevelStmt::HarborLsp);
    let has_kept_lsp_input_override = code_lines.iter().enumerate().any(|(idx, line)| {
        let trimmed = line.trim();
        row_nodes.get(idx).and_then(|entry| entry.map(|(k, _)| k))
            == Some(EnvrcTopLevelStmt::UseFlake)
            && trimmed.contains("nix-opencode-lsp")
    });
    let retire_lsp_watch = has_redundant_lsp_use_flake && !has_kept_lsp_input_override;

    let has_hardcoded_rust_store = raw_lines.iter().enumerate().any(|(idx, raw)| {
        matches!(
            row_nodes.get(idx).copied().flatten(),
            Some((EnvrcTopLevelStmt::PathAdd | EnvrcTopLevelStmt::Assignment, node))
                if !matches!(
                    classify_rust_default_store_node(raw, content, node),
                    RustStoreLineAction::None
                )
        )
    });

    let mut out_lines: Vec<String> = Vec::new();
    let mut hunks: Vec<DigestBoundHunk> = Vec::new();
    let mut changed = false;

    for (idx, (&line, &code_line)) in raw_lines.iter().zip(code_lines.iter()).enumerate() {
        let line_no = idx + 1;
        let code_trimmed = code_line.trim();
        let row_entry = row_nodes.get(idx).copied().flatten();
        let stmt_kind = row_entry.map(|(kind, _)| kind);

        // Rule (a): redundant opencode-lsp watch_file / use flake
        if retire_lsp_watch && let Some((EnvrcTopLevelStmt::WatchFile, node)) = row_entry {
            match classify_watch_file_node(line, content, node) {
                WatchFileAction::DeleteLine => {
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
                WatchFileAction::RewriteLine(rewritten) => {
                    changed = true;
                    hunks.push(DigestBoundHunk {
                        rule_id: "envrc.remove-opencode-lsp".to_owned(),
                        description: "strip redundant nix-opencode-lsp entry from watch_file"
                            .to_owned(),
                        start_line: line_no,
                        end_line: line_no,
                        before_sha256: sha256_hex(line.as_bytes()),
                        after_sha256: sha256_hex(rewritten.as_bytes()),
                    });
                    out_lines.push(rewritten);
                    continue;
                }
                WatchFileAction::ManualReview(reason) => {
                    findings.push(MigrationFinding {
                        relative_path: relative_path.to_path_buf(),
                        rule_id: "envrc.remove-opencode-lsp".to_owned(),
                        status: FindingStatus::ManualReviewRequired,
                        line: Some(line_no),
                        message: reason.to_owned(),
                    });
                    out_lines.push(line.to_owned());
                    continue;
                }
                WatchFileAction::None => {}
            }
        }
        if stmt_kind == Some(EnvrcTopLevelStmt::HarborLsp) {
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
        if stmt_kind == Some(EnvrcTopLevelStmt::Assignment)
            && is_standalone_min_free_zero(code_trimmed)
        {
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
        if stmt_kind == Some(EnvrcTopLevelStmt::UseFlake)
            && let Some(rewritten) = strip_inline_min_free_zero_prefix(line)
            && strip_inline_min_free_zero_prefix(code_line).is_some()
        {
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
        if let Some((EnvrcTopLevelStmt::PathAdd | EnvrcTopLevelStmt::Assignment, node)) = row_entry
        {
            match classify_rust_default_store_node(line, content, node) {
                RustStoreLineAction::DeleteLine => {
                    if allow_host_policy_retirement {
                        changed = true;
                        hunks.push(DigestBoundHunk {
                            rule_id: "envrc.retire-hardcoded-rust-store".to_owned(),
                            description:
                                "retire hardcoded /nix/store/...-rust-default-... starvation bypass"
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
                    message: "hardcoded /nix/store/...-rust-default-... hack requires --allow-host-policy-retirement to retire".to_owned(),
                });
                    out_lines.push(line.to_owned());
                    continue;
                }
                RustStoreLineAction::RewriteLine(rewritten) => {
                    if allow_host_policy_retirement {
                        changed = true;
                        hunks.push(DigestBoundHunk {
                        rule_id: "envrc.retire-hardcoded-rust-store".to_owned(),
                        description: "strip hardcoded /nix/store/...-rust-default-... segment from PATH while preserving project PATH entries".to_owned(),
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
                    rule_id: "envrc.retire-hardcoded-rust-store".to_owned(),
                    status: FindingStatus::HostPolicyRetirementRequired,
                    line: Some(line_no),
                    message: "hardcoded /nix/store/...-rust-default-... PATH segment requires --allow-host-policy-retirement to retire".to_owned(),
                });
                    out_lines.push(line.to_owned());
                    continue;
                }
                RustStoreLineAction::ManualReview(reason) => {
                    findings.push(MigrationFinding {
                        relative_path: relative_path.to_path_buf(),
                        rule_id: "envrc.retire-hardcoded-rust-store".to_owned(),
                        status: FindingStatus::ManualReviewRequired,
                        line: Some(line_no),
                        message: reason.to_owned(),
                    });
                    out_lines.push(line.to_owned());
                    continue;
                }
                RustStoreLineAction::None => {}
            }
        }
        if has_hardcoded_rust_store
            && stmt_kind == Some(EnvrcTopLevelStmt::Assignment)
            && is_rustc_wrapper_empty_line(code_trimmed)
        {
            if allow_host_policy_retirement {
                hunks.push(DigestBoundHunk {
                    rule_id: "envrc.retire-hardcoded-rust-store".to_owned(),
                    description:
                        "retire RUSTC_WRAPPER=\"\" starvation bypass paired with hardcoded rust store"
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
                message:
                    "RUSTC_WRAPPER=\"\" hack requires --allow-host-policy-retirement to retire"
                        .to_owned(),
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
    Ok(selected_shell_from_envrc(content, &code_lines, &row_nodes))
}

// ---------------------------------------------------------------------------
// Rule (c): Lossless .cargo/config[.toml] deduplication via toml_edit
// ---------------------------------------------------------------------------

const NATIVE_LINUX_TARGETS: &[&str] = &["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"];

#[derive(Debug, Clone, Default)]
struct CargoReplacementPolicy {
    harbor_dev_profile: bool,
    harbor_native_linker_targets: BTreeSet<&'static str>,
    host_jobs_policy: bool,
}

// The worker projection is evidence, not replacement checkout content. In
// particular, its per-worker parallelism must never end up in the project.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Projection {
    schema_version: u32,
    workspace_root: PathBuf,
    working_dir: PathBuf,
    eligible_for_remote: bool,
    project_cargo_home_override: Option<String>,
    files: Vec<ProjectedFile>,
    removed_keys: Vec<Removal>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectedFile {
    rel_path: PathBuf,
    original_digest: String,
}

#[derive(Deserialize)]
struct Removal {
    file: PathBuf,
    key: String,
}

fn project_config(root: &Path) -> Result<Option<Projection>> {
    let output = Command::new("harbor-rs")
        .args(["offload", "project-config", "--json", "--workspace-root"])
        .arg(root)
        .arg("--working-dir")
        .arg(root)
        .output();
    let output = match output {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("harbor-rs not installed; checking local Cargo policy only");
            return Ok(None);
        }
        result => result.context("running harbor-rs offload project-config")?,
    };
    ensure!(
        output.status.success(),
        "harbor-rs offload project-config failed: {}",
        output.status
    );
    serde_json::from_slice(&output.stdout)
        .map(Some)
        .context("invalid harbor-rs project-config report")
}

impl Projection {
    fn constrain(
        &self,
        root: &Path,
        rel: &Path,
        content: &str,
        policy: &mut CargoReplacementPolicy,
    ) -> Result<()> {
        let canonical_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        ensure!(
            self.schema_version == 1
                && (self.workspace_root == root || self.workspace_root == canonical_root)
                && (self.working_dir == root || self.working_dir == canonical_root),
            "unexpected Harbor projection version or workspace"
        );
        let mut files = self.files.iter().filter(|file| file.rel_path == rel);
        ensure!(
            files
                .next()
                .is_some_and(|file| file.original_digest == sha256_hex(content.as_bytes()))
                && files.next().is_none(),
            "missing, stale or ambiguous Harbor projection for {}",
            rel.display()
        );
        if !self.eligible_for_remote || self.project_cargo_home_override.is_some() {
            policy.harbor_native_linker_targets.clear();
            policy.harbor_dev_profile = false;
        }
        policy.host_jobs_policy &= self.eligible_for_remote
            && self
                .removed_keys
                .iter()
                .any(|key| key.file == rel && key.key == "build.jobs");
        Ok(())
    }
}

fn cast_nix_node<T: rnix::ast::AstNode>(node: rnix::SyntaxNode) -> Option<T> {
    T::cast(node)
}

fn nix_attr_name(attr: &Attr) -> String {
    match attr {
        Attr::Ident(id) => id.to_string(),
        Attr::Str(s) => s.to_string().trim_matches('"').to_owned(),
        Attr::Dynamic(d) => d.to_string(),
    }
}

fn find_flake_outputs_expr(root: &rnix::Root) -> Option<Expr> {
    let mut expr = root.expr()?;
    while let Expr::Paren(p) = expr {
        expr = p.expr()?;
    }
    let Expr::AttrSet(attrset) = expr else {
        return None;
    };
    for entry in attrset.entries() {
        if let Entry::AttrpathValue(binding) = entry
            && let Some(attrpath) = binding.attrpath()
        {
            let names: Vec<String> = attrpath.attrs().map(|a| nix_attr_name(&a)).collect();
            if names.len() == 1 && names[0] == "outputs" {
                return binding.value();
            }
        }
    }
    None
}

fn nix_syntax(node: &impl rnix::ast::AstNode) -> &rnix::SyntaxNode {
    node.syntax()
}

enum ShellBinding {
    Input,
    Builtin,
    Local(Expr),
}

// Resolve only lexical `let` bindings. Searching all descendants by their
// final attribute name can mistake an unused package or shell for this one.
fn shell_binding(node: &rnix::SyntaxNode, name: &str) -> Option<ShellBinding> {
    // Nix booleans and null are identifiers and can be shadowed.
    let builtin = matches!(name, "true" | "false" | "null");
    for ancestor in node.ancestors().skip(1) {
        if let Some(lambda) = cast_nix_node::<rnix::ast::Lambda>(ancestor.clone()) {
            let matches_name =
                |id: rnix::ast::Ident| id.ident_token().is_some_and(|token| token.text() == name);
            let input = match lambda.param()? {
                rnix::ast::Param::IdentParam(id) => matches_name(id.ident()?),
                rnix::ast::Param::Pattern(pattern) => {
                    pattern
                        .pat_bind()
                        .and_then(|bind| bind.ident())
                        .is_some_and(matches_name)
                        || pattern.pat_entries().any(|entry| {
                            (builtin || entry.default().is_none())
                                && entry.ident().is_some_and(matches_name)
                        })
                }
            };
            if builtin && !input {
                continue;
            }
            return input.then_some(ShellBinding::Input);
        }
        if cast_nix_node::<AttrSet>(ancestor.clone()).is_some_and(|set| set.rec_token().is_some()) {
            return None;
        }
        let Some(scope) = cast_nix_node::<rnix::ast::LetIn>(ancestor) else {
            continue;
        };
        for entry in scope.entries() {
            match entry {
                Entry::AttrpathValue(binding) => {
                    let path = binding.attrpath()?;
                    let mut attrs = path.attrs();
                    if nix_attr_name(&attrs.next()?) == name {
                        return attrs
                            .next()
                            .is_none()
                            .then_some(ShellBinding::Local(binding.value()?));
                    }
                }
                Entry::Inherit(inherit)
                    if inherit.attrs().any(|attr| nix_attr_name(&attr) == name) =>
                {
                    return None;
                }
                Entry::Inherit(_) => {}
            }
        }
    }
    builtin.then_some(ShellBinding::Builtin)
}

/// Only follow expressions whose return value is statically known. In
/// particular, do not descend into conditionals, unused bindings or arguments.
fn returned_expr(mut expr: Expr) -> Option<Expr> {
    // Bound alias cycles without evaluating the project's flake.
    for _ in 0..16 {
        expr = match expr {
            Expr::Paren(p) => p.expr()?,
            Expr::LetIn(scope) => scope.body()?,
            Expr::Ident(id) => match shell_binding(nix_syntax(&id), id.ident_token()?.text())? {
                ShellBinding::Local(value) => value,
                ShellBinding::Builtin => return Some(Expr::Ident(id)),
                ShellBinding::Input => return None,
            },
            other => return Some(other),
        };
    }
    None
}

fn called_function(expr: Expr) -> Option<(rnix::ast::Select, Expr)> {
    let Expr::Apply(call) = returned_expr(expr)? else {
        return None;
    };
    let Expr::Select(function) = returned_expr(call.lambda()?)? else {
        return None;
    };
    function
        .or_token()
        .is_none()
        .then_some((function, call.argument()?))
}

fn harbor_call(function: &rnix::ast::Select, makers: &[&str]) -> bool {
    let (Some(Expr::Ident(root)), Some(path)) = (function.expr(), function.attrpath()) else {
        return false;
    };
    let name = root.to_string();
    if !matches!(
        shell_binding(nix_syntax(&root), &name),
        Some(ShellBinding::Input)
    ) {
        return false;
    }
    let mut attrs = path.attrs().map(|attr| nix_attr_name(&attr));
    let source = if name == "inputs" {
        attrs.next()
    } else {
        Some(name)
    };
    if !matches!(
        source.as_deref(),
        Some("harbor" | "harbor-rs" | "harbor_rs")
    ) || attrs.next().as_deref() != Some("lib")
    {
        return false;
    }
    let mut maker = attrs.next();
    if maker.as_deref() == Some("rust") {
        maker = attrs.next();
    }
    maker.is_some_and(|name| makers.contains(&name.as_str())) && attrs.next().is_none()
}

fn constrain_shell(policy: &mut CargoReplacementPolicy, expr: Expr) -> Option<()> {
    let (function, args) = called_function(expr)?;
    if harbor_call(
        &function,
        &[
            "mkDevShell",
            "mkDevShells",
            "mkRustDevShell",
            "mkToolchainShell",
        ],
    ) {
        return constrain_options(policy, args, HarborArgs::Shell);
    }
    // `tc.craneLib.devShell` only counts when this particular toolchain
    // came from Harbor, not when some other package used `mkToolchain`.
    if !function
        .attrpath()?
        .attrs()
        .map(|attr| nix_attr_name(&attr))
        .eq(["craneLib", "devShell"])
    {
        return None;
    }
    constrain_toolchain(policy, function.expr()?)?;
    constrain_options(policy, args, HarborArgs::Shell)
}

fn is_nix_system_key(name: &str) -> bool {
    matches!(
        name,
        "x86_64-linux"
            | "aarch64-linux"
            | "aarch64-darwin"
            | "x86_64-darwin"
            | "i686-linux"
            | "armv7l-linux"
            | "riscv64-linux"
            | "x86_64-windows"
            | "aarch64-windows"
    )
}

fn collect_shell_exprs_from_dev_shells_attr(
    expr: &Expr,
    selected_shell: &str,
    allow_system_nesting: bool,
    out: &mut Vec<Expr>,
) {
    let Some(expr) = returned_expr(expr.clone()) else {
        return;
    };
    match expr {
        Expr::AttrSet(set) => {
            for entry in set.entries() {
                match entry {
                    Entry::AttrpathValue(binding) => {
                        if let Some(attrpath) = binding.attrpath()
                            && let Some(val) = binding.value()
                        {
                            let names: Vec<String> =
                                attrpath.attrs().map(|a| nix_attr_name(&a)).collect();
                            if (names.len() == 1 && names[0] == selected_shell)
                                || (names.len() == 2 && names[1] == selected_shell)
                            {
                                out.push(val);
                            } else if allow_system_nesting
                                && names.len() == 1
                                && is_nix_system_key(&names[0])
                            {
                                collect_shell_exprs_from_dev_shells_attr(
                                    &val,
                                    selected_shell,
                                    false,
                                    out,
                                );
                            }
                        }
                    }
                    Entry::Inherit(inherit) => {
                        for attr in inherit.attrs() {
                            if inherit.from().is_none()
                                && nix_attr_name(&attr) == selected_shell
                                && let Some(ShellBinding::Local(value)) =
                                    shell_binding(nix_syntax(&inherit), selected_shell)
                            {
                                out.push(value);
                            }
                        }
                    }
                }
            }
        }
        Expr::BinOp(binop) if binop.operator() == Some(BinOpKind::Update) => {
            // Only a literal overlay can prove that the original shell
            // survived. `inherit (other) default` and dynamic names can
            // replace it without providing a statically visible expression.
            let Some(Expr::AttrSet(rhs)) = binop.rhs().and_then(returned_expr) else {
                return;
            };
            if allow_system_nesting {
                return;
            }
            for entry in rhs.entries() {
                let Entry::AttrpathValue(binding) = entry else {
                    return;
                };
                let Some(path) = binding.attrpath() else {
                    return;
                };
                let mut attrs = path.attrs();
                let (Some(Attr::Ident(key)), None) = (attrs.next(), attrs.next()) else {
                    return;
                };
                if key.to_string() == selected_shell {
                    out.extend(binding.value());
                    return;
                }
            }
            if let Some(lhs @ (Expr::AttrSet(_) | Expr::Apply(_))) =
                binop.lhs().and_then(returned_expr)
            {
                collect_shell_exprs_from_dev_shells_attr(&lhs, selected_shell, false, out);
            }
        }
        Expr::Apply(_)
            if matches!(selected_shell, "default" | "windows" | "macos" | "cross")
                && called_function(expr.clone())
                    .is_some_and(|(func, _)| harbor_call(&func, &["mkDevShells"])) =>
        {
            out.push(expr);
        }
        _ => {}
    }
}

fn extract_selected_shell_exprs(outputs_expr: &Expr, selected_shell: &str) -> Vec<Expr> {
    let mut shell_exprs = Vec::new();
    let Expr::Lambda(outputs) = outputs_expr else {
        return shell_exprs;
    };
    let Some(Expr::AttrSet(returned)) = outputs.body().and_then(returned_expr) else {
        return shell_exprs;
    };
    for entry in returned.entries() {
        let Entry::AttrpathValue(binding) = entry else {
            continue;
        };
        let Some(attrpath) = binding.attrpath() else {
            continue;
        };
        let Some(val) = binding.value() else {
            continue;
        };
        let names: Vec<String> = attrpath.attrs().map(|a| nix_attr_name(&a)).collect();
        let is_direct_shell =
            (names.len() == 3 && names[0] == "devShells" && names[2] == selected_shell)
                || (names.len() == 2 && names[0] == "devShells" && names[1] == selected_shell)
                || ((names.len() == 1 || names.len() == 2)
                    && names[0] == "devShell"
                    && selected_shell == "default");
        if is_direct_shell {
            shell_exprs.push(val);
        } else if (names.len() == 1 || names.len() == 2) && names[0] == "devShells" {
            collect_shell_exprs_from_dev_shells_attr(
                &val,
                selected_shell,
                names.len() == 1,
                &mut shell_exprs,
            );
        }
    }
    shell_exprs
}

fn constrain_toolchain(policy: &mut CargoReplacementPolicy, expr: Expr) -> Option<()> {
    let (maker, args) = called_function(expr)?;
    if !harbor_call(&maker, &["mkToolchain"]) {
        return None;
    }
    constrain_options(policy, args, HarborArgs::Toolchain)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HarborArgs {
    Shell,
    Toolchain,
    CargoConfig,
}

// Only inspect the selected shell and its toolchain. A missing option takes
// Harbor's default; a present but unresolved option is never proof of it.
fn constrain_options(
    policy: &mut CargoReplacementPolicy,
    args: Expr,
    scope: HarborArgs,
) -> Option<()> {
    let Expr::AttrSet(set) = returned_expr(args)? else {
        return None;
    };
    for entry in set.entries() {
        match entry {
            Entry::AttrpathValue(binding) => {
                let path = binding.attrpath()?;
                let mut attrs = path.attrs();
                let mut name = attr_segment_name(attrs.next()?)?;
                if name == "cargoConfigArgs"
                    && let Some(field) = attrs.next()
                {
                    name = attr_segment_name(field)?;
                }
                constrain_option(policy, scope, &name, binding.value())?;
            }
            Entry::Inherit(inherit) => {
                for attr in inherit.attrs() {
                    let name = attr_segment_name(attr)?;
                    if name == "craneLib"
                        && scope == HarborArgs::Shell
                        && let Some(from) = inherit.from()
                    {
                        constrain_toolchain(policy, from.expr()?)?;
                        continue;
                    }
                    let value = if inherit.from().is_none()
                        && let Some(ShellBinding::Local(value)) =
                            shell_binding(nix_syntax(&inherit), &name)
                    {
                        Some(value)
                    } else {
                        None
                    };
                    constrain_option(policy, scope, &name, value)?;
                }
            }
        }
    }
    Some(())
}

fn constrain_option(
    policy: &mut CargoReplacementPolicy,
    scope: HarborArgs,
    name: &str,
    value: Option<Expr>,
) -> Option<()> {
    match name {
        "craneLib" if scope == HarborArgs::Shell => {
            let Expr::Select(select) = returned_expr(value?)? else {
                return None;
            };
            if select.or_token().is_some() || select.attrpath()?.to_string() != "craneLib" {
                return None;
            }
            constrain_toolchain(policy, select.expr()?)?;
        }
        // A custom config replaces the generated config rather than extending it.
        "cargoConfig" | "rsHarborCargoConfig" => return None,
        "cargoConfigArgs" => {
            if scope == HarborArgs::CargoConfig {
                return None;
            }
            constrain_options(policy, value?, HarborArgs::CargoConfig)?;
        }
        "enableDevProfileOpts" | "enableMold" | "useMold" => {
            let literal = value.and_then(returned_expr).and_then(|expr| match expr {
                Expr::Ident(id) => id.ident_token(),
                _ => None,
            });
            let literal = literal.as_ref().map(rnix::SyntaxToken::text);
            match (name, literal) {
                (_, Some("true")) => {}
                ("enableDevProfileOpts", _) => policy.harbor_dev_profile = false,
                ("enableMold", Some("null")) => {
                    policy
                        .harbor_native_linker_targets
                        .remove("x86_64-unknown-linux-gnu");
                }
                _ => policy.harbor_native_linker_targets.clear(),
            }
        }
        "linker" => {
            let linker = value
                .and_then(returned_expr)
                .as_ref()
                .and_then(nix_string_literal);
            if !matches!(linker.as_deref(), Some("clang" | "mold")) {
                policy.harbor_native_linker_targets.clear();
            }
        }
        "crossTargets" => {
            if let Some(Expr::List(list)) = value.and_then(returned_expr)
                && let Some(targets) = list
                    .items()
                    .map(|item| nix_string_literal(&returned_expr(item)?))
                    .collect::<Option<BTreeSet<_>>>()
            {
                policy
                    .harbor_native_linker_targets
                    .retain(|target| targets.contains(*target));
            } else {
                policy.harbor_native_linker_targets.clear();
            }
        }
        _ => {}
    }
    Some(())
}

fn detect_cargo_replacement_policy(
    flake_content: Option<&str>,
    selected_shell: Option<&str>,
    allow_host_policy_retirement: bool,
) -> CargoReplacementPolicy {
    let mut policy = CargoReplacementPolicy {
        harbor_dev_profile: false,
        harbor_native_linker_targets: BTreeSet::new(),
        host_jobs_policy: allow_host_policy_retirement,
    };
    let (Some(content), Some(selected_shell)) = (flake_content, selected_shell) else {
        return policy;
    };
    let parsed = rnix::Root::parse(content);
    if !parsed.errors().is_empty() {
        return policy;
    }
    let Some(outputs) = find_flake_outputs_expr(&parsed.tree()) else {
        return policy;
    };
    let shells = extract_selected_shell_exprs(&outputs, selected_shell);
    if shells.is_empty() {
        return policy;
    }
    policy.harbor_dev_profile = true;
    policy
        .harbor_native_linker_targets
        .extend(NATIVE_LINUX_TARGETS);
    for shell in shells {
        if constrain_shell(&mut policy, shell).is_none() {
            policy.harbor_dev_profile = false;
            policy.harbor_native_linker_targets.clear();
            break;
        }
    }
    policy
}

fn table_is_effectively_empty(table: &dyn TableLike) -> bool {
    table.is_empty()
}

fn plan_cargo_config_migration(
    relative_path: &Path,
    content: &str,
    policy: &CargoReplacementPolicy,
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

    // 1. Deduplicate Harbor-managed [profile.dev] and [profile.dev.package."*"]
    //    stanzas ONLY when Harbor dev-profile replacement is verified in flake.nix.
    let mut profile_dev_removed = false;
    let mut profile_dev_unverified = false;
    if let Some(profile_item) = doc.get_mut("profile")
        && let Some(profile_table) = profile_item.as_table_like_mut()
    {
        if let Some(dev_item) = profile_table.get_mut("dev")
            && let Some(dev_table) = dev_item.as_table_like_mut()
        {
            if dev_table.get("debug").and_then(Item::as_str) == Some("line-tables-only") {
                if policy.harbor_dev_profile {
                    dev_table.remove("debug");
                    profile_dev_removed = true;
                } else {
                    profile_dev_unverified = true;
                }
            }
            if dev_table.get("split-debuginfo").and_then(Item::as_str) == Some("unpacked") {
                if policy.harbor_dev_profile {
                    dev_table.remove("split-debuginfo");
                    profile_dev_removed = true;
                } else {
                    profile_dev_unverified = true;
                }
            }
            if let Some(pkg_item) = dev_table.get_mut("package")
                && let Some(pkg_table) = pkg_item.as_table_like_mut()
            {
                if let Some(wild_item) = pkg_table.get_mut("*")
                    && let Some(wild_table) = wild_item.as_table_like_mut()
                {
                    if wild_table.get("debug").and_then(Item::as_bool) == Some(false) {
                        if policy.harbor_dev_profile {
                            wild_table.remove("debug");
                            profile_dev_removed = true;
                        } else {
                            profile_dev_unverified = true;
                        }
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
    } else if profile_dev_unverified {
        findings.push(MigrationFinding {
            relative_path: relative_path.to_path_buf(),
            rule_id: "cargo-config.dedup-profile-dev".to_owned(),
            status: FindingStatus::ManualReviewRequired,
            line: None,
            message: "[profile.dev] dev-profile stanza kept because Harbor dev-profile replacement is not verified in flake.nix".to_owned(),
        });
    }

    // 2. Remove recognized [build].jobs = 2 | 8 clamps ONLY when host bounded
    //    defaults are confirmed (--allow-host-policy-retirement).
    let mut jobs_removed: Option<i64> = None;
    let mut jobs_unverified: Option<i64> = None;
    if let Some(build_item) = doc.get_mut("build")
        && let Some(build_table) = build_item.as_table_like_mut()
    {
        if let Some(jobs) = build_table.get("jobs").and_then(Item::as_integer)
            && matches!(jobs, 2 | 8)
        {
            if policy.host_jobs_policy {
                build_table.remove("jobs");
                jobs_removed = Some(jobs);
            } else {
                jobs_unverified = Some(jobs);
            }
        }
        if table_is_effectively_empty(build_table) {
            doc.remove("build");
        }
    }
    if let Some(jobs) = jobs_removed {
        hunks.push(DigestBoundHunk {
            rule_id: "cargo-config.remove-build-jobs-clamp".to_owned(),
            description: format!(
                "remove recognized [build].jobs = {jobs} clamp superseded by host bounded defaults"
            ),
            start_line: 1,
            end_line: content.lines().count().max(1),
            before_sha256: sha256_hex(content.as_bytes()),
            after_sha256: String::new(),
        });
    } else if let Some(jobs) = jobs_unverified {
        findings.push(MigrationFinding {
            relative_path: relative_path.to_path_buf(),
            rule_id: "cargo-config.remove-build-jobs-clamp".to_owned(),
            status: FindingStatus::HostPolicyRetirementRequired,
            line: None,
            message: format!(
                "[build].jobs = {jobs} clamp requires --allow-host-policy-retirement to confirm host bounded defaults"
            ),
        });
    }

    // 3. Remove native Linux `linker = "gcc"` clamp ONLY when Harbor clang/mold
    //    linker replacement is verified in flake.nix; preserve ALL semantic
    //    rustflags, WASM/Thumb/MSVC/Darwin/Android/cfg targets, aliases, and [patch.crates-io].
    let mut removed_linker_targets = Vec::new();
    let mut unverified_linker_targets = Vec::new();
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
                    if policy.harbor_native_linker_targets.contains(key.as_str()) {
                        entry_table.remove("linker");
                        removed_linker_targets.push(key.clone());
                    } else {
                        unverified_linker_targets.push(key.clone());
                    }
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
    for target in unverified_linker_targets {
        findings.push(MigrationFinding {
            relative_path: relative_path.to_path_buf(),
            rule_id: "cargo-config.remove-native-gcc-linker".to_owned(),
            status: FindingStatus::ManualReviewRequired,
            line: None,
            message: format!(
                "[target.{target}].linker = \"gcc\" kept because Harbor clang/mold replacement is not verified in flake.nix"
            ),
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

/// Current authoritative key from `harbor-macos-sdk-pin/flake.nix#attic.publicKey`.
/// Never flagged as stale when already rotated to the active pin.
const CURRENT_HARBOR_MACOS_SDK_KEY: &str =
    "harbor-macos-sdk:MLRX9qZASKwDh48UWON67cvYxfEbqvjfIZQmGwt1v1E=";

fn is_stale_substituter(value: &str, has_current_macos_sdk_key: bool) -> bool {
    let trimmed = value.trim_end_matches('/');
    if trimmed == "https://attic.candee.baby/harbor-macos-sdk" && has_current_macos_sdk_key {
        return false;
    }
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
    if value == CURRENT_HARBOR_MACOS_SDK_KEY {
        return false;
    }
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

struct NixConfigTargets {
    block: Option<(rnix::ast::AttrpathValue, AttrSet)>,
    dotted: Vec<(String, rnix::ast::AttrpathValue)>,
}

fn attr_segment_name(attr: Attr) -> Option<String> {
    match attr {
        Attr::Ident(ident) => Some(ident.to_string()),
        Attr::Str(s) => {
            let raw = s.to_string();
            if raw.contains("${") {
                None
            } else {
                raw.strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .map(str::to_owned)
            }
        }
        Attr::Dynamic(_) => None,
    }
}

fn find_nix_config_targets(root: &rnix::Root) -> NixConfigTargets {
    let mut targets = NixConfigTargets {
        block: None,
        dotted: Vec::new(),
    };
    let Some(Expr::AttrSet(top_set)) = root.expr() else {
        return targets;
    };
    for entry in top_set.entries() {
        let Entry::AttrpathValue(binding) = entry else {
            continue;
        };
        let Some(attrpath) = binding.attrpath() else {
            continue;
        };
        let names: Option<Vec<String>> = attrpath.attrs().map(attr_segment_name).collect();
        let Some(names) = names else {
            continue;
        };
        if names.as_slice() == ["nixConfig"]
            && let Some(Expr::AttrSet(nix_cfg_set)) = binding.value()
        {
            targets.block = Some((binding, nix_cfg_set));
        } else if names.len() == 2 && names[0] == "nixConfig" {
            targets.dotted.push((names[1].clone(), binding));
        }
    }
    targets
}

type CacheAttrRewrite = (bool, Range<usize>, Option<String>, usize, String);
type PendingTextReplacement = (Range<usize>, Option<String>, usize, usize, String);

fn extract_nix_cache_values(val_expr: &Expr) -> Option<(bool, Vec<String>)> {
    if let Some(list_items) = nix_list_string_literals(val_expr) {
        Some((false, list_items.into_iter().map(|(s, _)| s).collect()))
    } else {
        nix_string_literal(val_expr)
            .map(|single| (true, single.split_whitespace().map(str::to_owned).collect()))
    }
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
    let targets = find_nix_config_targets(&root);
    if targets.block.is_none() && targets.dotted.is_empty() {
        return Ok(());
    }

    // Collect every cache-related binding from both `nixConfig = { ... };` and
    // dotted `nixConfig.<attr> = ...;` forms.
    let mut total_block_entries = 0usize;
    let mut non_cache_block_entries = 0usize;
    let mut cache_bindings: Vec<(
        bool,
        String,
        rnix::ast::AttrpathValue,
        Expr,
        bool,
        Vec<String>,
    )> = Vec::new();

    if let Some((_, ref nix_config_set)) = targets.block {
        for entry in nix_config_set.entries() {
            total_block_entries += 1;
            let Entry::AttrpathValue(binding) = entry else {
                non_cache_block_entries += 1;
                continue;
            };
            let Some(attrpath) = binding.attrpath() else {
                non_cache_block_entries += 1;
                continue;
            };
            let attr_name = attrpath.to_string().trim_matches('"').to_owned();
            if !STALE_CACHE_ATTRS.contains(&attr_name.as_str()) {
                non_cache_block_entries += 1;
                continue;
            }
            let Some(val_expr) = binding.value() else {
                non_cache_block_entries += 1;
                continue;
            };
            let Some((is_string_attr, items)) = extract_nix_cache_values(&val_expr) else {
                non_cache_block_entries += 1;
                continue;
            };
            cache_bindings.push((true, attr_name, binding, val_expr, is_string_attr, items));
        }
    }
    for (attr_name, binding) in &targets.dotted {
        if !STALE_CACHE_ATTRS.contains(&attr_name.as_str()) {
            continue;
        }
        let Some(val_expr) = binding.value() else {
            continue;
        };
        let Some((is_string_attr, items)) = extract_nix_cache_values(&val_expr) else {
            continue;
        };
        cache_bindings.push((
            false,
            attr_name.clone(),
            binding.clone(),
            val_expr,
            is_string_attr,
            items,
        ));
    }

    // Check whether the current authoritative harbor-macos-sdk key is declared
    // so updating a repo to the active pin does not classify it as stale.
    let has_current_macos_sdk_key = cache_bindings.iter().any(|(_, attr, _, _, _, items)| {
        attr.contains("trusted-public-keys")
            && items
                .iter()
                .any(|item| item == CURRENT_HARBOR_MACOS_SDK_KEY)
    });

    let mut stale_entries_found: Vec<(String, usize, String)> = Vec::new();
    let mut cache_attr_rewrites: Vec<CacheAttrRewrite> = Vec::new();
    let mut fully_removed_block_attrs = 0usize;

    for (in_block, attr_name, binding, val_expr, is_string_attr, items) in cache_bindings {
        let is_key_attr = attr_name.contains("trusted-public-keys");
        let mut kept: Vec<String> = Vec::new();
        let mut stale_in_attr: Vec<String> = Vec::new();
        for literal in &items {
            let stale = if is_key_attr {
                is_stale_trusted_public_key(literal)
            } else {
                is_stale_substituter(literal, has_current_macos_sdk_key)
            };
            if stale {
                stale_in_attr.push(literal.clone());
            } else {
                kept.push(literal.clone());
            }
        }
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
        let line_no = line_number_at(content, binding_range.start);
        for s in &stale_in_attr {
            stale_entries_found.push((attr_name.clone(), line_no, s.clone()));
        }

        if kept.is_empty() {
            if in_block {
                fully_removed_block_attrs += 1;
            }
            let span = expand_to_full_line_span(content, binding_range, false);
            cache_attr_rewrites.push((
                in_block,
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
                in_block,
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
    let remove_whole_block = targets.block.is_some()
        && total_block_entries > 0
        && non_cache_block_entries == 0
        && fully_removed_block_attrs == total_block_entries;

    let mut pending_replacements: Vec<PendingTextReplacement> = Vec::new();
    if remove_whole_block && let Some((ref nix_config_binding, _)) = targets.block {
        let span = expand_to_full_line_span(content, ast_range(nix_config_binding), true);
        let start_line = line_number_at(content, span.start);
        let end_line = line_number_at(content, span.end.saturating_sub(1));
        let stale_summary: BTreeSet<&str> = stale_entries_found
            .iter()
            .map(|(_, _, val)| val.as_str())
            .collect();
        pending_replacements.push((
            span,
            None,
            start_line,
            end_line,
            format!(
                "retire stale flake.nix nixConfig block ({})",
                stale_summary.into_iter().collect::<Vec<_>>().join(", ")
            ),
        ));
    }
    for (in_block, span, replacement, line_no, description) in cache_attr_rewrites {
        if in_block && remove_whole_block {
            continue;
        }
        pending_replacements.push((span, replacement, line_no, line_no, description));
    }

    pending_replacements.sort_by_key(|a| std::cmp::Reverse(a.0.start));
    for (span, replacement, start_line, end_line, description) in pending_replacements {
        let before_slice = &content[span.clone()];
        let after_slice = replacement.as_deref().unwrap_or("");
        after_content.replace_range(span, after_slice);
        hunks.push(DigestBoundHunk {
            rule_id: "flake.retire-stale-nix-config".to_owned(),
            description,
            start_line,
            end_line,
            before_sha256: sha256_hex(before_slice.as_bytes()),
            after_sha256: sha256_hex(after_slice.as_bytes()),
        });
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
