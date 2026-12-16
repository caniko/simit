//! Structured CI audit diagnostics, workflow YAML validation, and
//! workflow-independent forge identity resolution.
//!
//! Finding variants are marked `#[non_exhaustive]` so downstream modules
//! (such as provenance-aware revision drift checks) can extend `AuditFinding`
//! without breaking callers.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use camino::Utf8PathBuf;
use serde::{Deserialize, Serialize};

use crate::ci_resolution::CiBackend;
use crate::cli::{CiProvider, Platform};
use crate::config::{CiConfig, ProjectConfig};
use crate::registry::{self, FeatureStatus, WorkflowFile};

const CANIX_PROJECT_TREE_CONFIG_ENV: &str = "CANIX_PROJECT_TREE_CONFIG";
const CANIX_PROJECT_TREE_RELATIVE_PATH: &str = "canix/project-tree.json";

/// Hosting forge platform resolved independently of generated workflow files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum ForgeKind {
    Github,
    Forgejo,
    Gitlab,
    Unknown,
}

impl ForgeKind {
    /// Canonical lowercase forge name matching `simit projects facts` and Canix policy.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Forgejo => "forgejo",
            Self::Gitlab => "gitlab",
            Self::Unknown => "unknown",
        }
    }

    /// Corresponding Simit CI platform when the forge is known.
    pub const fn as_platform(self) -> Option<Platform> {
        match self {
            Self::Github => Some(Platform::Github),
            Self::Forgejo => Some(Platform::Forgejo),
            Self::Gitlab => Some(Platform::Gitlab),
            Self::Unknown => None,
        }
    }

    /// Parse a provider name from Canix `project-tree.json` or operator policy.
    pub fn from_provider_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "github" => Self::Github,
            "forgejo" | "gitea" => Self::Forgejo,
            "gitlab" => Self::Gitlab,
            _ => Self::Unknown,
        }
    }
}

/// Metadata source used to determine a repository's hosting forge identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum ForgeIdentitySource {
    /// Derived from the checkout's `origin` git remote URL.
    GitRemote,
    /// Derived from `Cargo.toml` `[package].repository` or `[workspace.package].repository`.
    CargoMetadata,
}

/// Repository forge identity resolved from git remotes, repository metadata,
/// and optional forge policy — never inferred from workflow target directories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForgeIdentity {
    pub forge: ForgeKind,
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coordinate: Option<String>,
    pub source: ForgeIdentitySource,
}

/// Host-to-forge mapping aligned with Canix's `project_tree` definitions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForgePolicy {
    hosts: BTreeMap<String, ForgeKind>,
}

#[derive(Debug, Deserialize)]
struct CanixProjectTreeFile {
    #[serde(default)]
    sources: Vec<CanixProjectTreeSource>,
}

#[derive(Debug, Deserialize)]
struct CanixProjectTreeSource {
    provider: String,
    host: String,
}

impl ForgePolicy {
    /// Load built-in public forge hosts plus any optional Canix `project-tree.json`
    /// source overrides. Missing or unreadable optional policy files fall back
    /// cleanly to built-in defaults.
    pub fn load() -> Self {
        let mut policy = Self::builtin();
        if let Some(path) = canix_project_tree_config_path()
            && let Ok(raw) = fs::read_to_string(path)
            && let Ok(parsed) = serde_json::from_str::<CanixProjectTreeFile>(&raw)
        {
            for source in parsed.sources {
                let forge = ForgeKind::from_provider_name(&source.provider);
                if forge != ForgeKind::Unknown {
                    let host = normalize_host(&source.host);
                    if !host.is_empty() {
                        policy.hosts.insert(host, forge);
                    }
                }
            }
        }
        policy
    }

    /// Built-in public forge hosts aligned with Canix `project_tree::default_sources`.
    pub fn builtin() -> Self {
        let mut hosts = BTreeMap::new();
        hosts.insert("github.com".to_owned(), ForgeKind::Github);
        hosts.insert("gitlab.com".to_owned(), ForgeKind::Gitlab);
        hosts.insert("codeberg.org".to_owned(), ForgeKind::Forgejo);
        hosts.insert("codefloe.com".to_owned(), ForgeKind::Forgejo);
        Self { hosts }
    }

    /// Construct a policy starting from built-in hosts and layering explicit
    /// host overrides (useful for deterministic unit tests).
    pub fn with_hosts(overrides: BTreeMap<String, ForgeKind>) -> Self {
        let mut policy = Self::builtin();
        for (host, forge) in overrides {
            let normalized = normalize_host(&host);
            if !normalized.is_empty() {
                policy.hosts.insert(normalized, forge);
            }
        }
        policy
    }

    /// Resolve a forge host to its [`ForgeKind`], stripping any optional `:port`.
    pub fn resolve_host(&self, host: &str) -> ForgeKind {
        let normalized = normalize_host(host);
        self.hosts
            .get(&normalized)
            .copied()
            .unwrap_or(ForgeKind::Unknown)
    }
}

fn normalize_host(host: &str) -> String {
    let trimmed = host.trim();
    let without_port = trimmed.split(':').next().unwrap_or(trimmed);
    without_port.to_ascii_lowercase()
}

fn canix_project_tree_config_path() -> Option<PathBuf> {
    if let Some(explicit) = env::var_os(CANIX_PROJECT_TREE_CONFIG_ENV)
        && !explicit.is_empty()
    {
        return Some(PathBuf::from(explicit));
    }
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join(CANIX_PROJECT_TREE_RELATIVE_PATH));
    }
    env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".config")
                .join(CANIX_PROJECT_TREE_RELATIVE_PATH)
        })
}

/// Resolve a checkout's hosting forge identity using the active [`ForgePolicy`].
///
/// Inspects the git `origin` remote first, falling back to `Cargo.toml`
/// repository metadata when git remote metadata is unavailable. Never inspects
/// workflow directories or `[ci].platform`.
pub fn resolve_forge_identity(workspace_root: &Path) -> Option<ForgeIdentity> {
    resolve_forge_identity_with_policy(workspace_root, &ForgePolicy::load())
}

/// Resolve a checkout's hosting forge identity using an explicit [`ForgePolicy`].
pub fn resolve_forge_identity_with_policy(
    workspace_root: &Path,
    policy: &ForgePolicy,
) -> Option<ForgeIdentity> {
    if let Ok(coordinate) = registry::origin_coordinate(workspace_root)
        && let Some(identity) =
            identity_from_coordinate(coordinate, ForgeIdentitySource::GitRemote, policy)
    {
        return Some(identity);
    }
    if let Some(url) = cargo_repository_url(workspace_root)
        && let Some(coordinate) = registry::coordinate_from_remote(&url)
    {
        return identity_from_coordinate(coordinate, ForgeIdentitySource::CargoMetadata, policy);
    }
    None
}

fn identity_from_coordinate(
    coordinate: String,
    source: ForgeIdentitySource,
    policy: &ForgePolicy,
) -> Option<ForgeIdentity> {
    let host = coordinate.split('/').next()?.trim().to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let forge = policy.resolve_host(&host);
    Some(ForgeIdentity {
        forge,
        host,
        coordinate: Some(coordinate),
        source,
    })
}

fn cargo_repository_url(workspace_root: &Path) -> Option<String> {
    let raw = fs::read_to_string(workspace_root.join("Cargo.toml")).ok()?;
    let document = raw.parse::<toml_edit::DocumentMut>().ok()?;
    for path in [
        &["package", "repository"][..],
        &["workspace", "package", "repository"][..],
    ] {
        let mut cursor = document.as_item();
        let mut found = true;
        for segment in path {
            if let Some(next) = cursor.get(segment) {
                cursor = next;
            } else {
                found = false;
                break;
            }
        }
        if found
            && let Some(url) = cursor.as_str()
            && !url.trim().is_empty()
        {
            return Some(url.trim().to_owned());
        }
    }
    None
}

/// Structured YAML syntax failure for a workflow file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowYamlError {
    pub path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
    pub message: String,
}

impl WorkflowYamlError {
    /// Human-readable one-line summary including `path:line:column` when known.
    pub fn display_summary(&self) -> String {
        match (self.line, self.column) {
            (Some(line), Some(column)) => {
                format!("{}:{line}:{column}: {}", self.path.display(), self.message)
            }
            (Some(line), None) => format!("{}:{line}: {}", self.path.display(), self.message),
            _ => format!("{}: {}", self.path.display(), self.message),
        }
    }

    /// Convert into an [`AuditFinding::InvalidWorkflow`].
    pub fn into_finding(self) -> AuditFinding {
        AuditFinding::InvalidWorkflow {
            path: self.path,
            line: self.line,
            column: self.column,
            message: self.message,
        }
    }
}

/// Whether a collected workflow path is a YAML document (as opposed to Jsonnet).
pub fn is_yaml_workflow_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml"))
}

/// Parse a YAML workflow file and return structured location metadata on syntax failure.
pub fn parse_workflow_yaml(
    relative_path: &Path,
    content: &str,
) -> Result<serde_yaml::Value, WorkflowYamlError> {
    let to_error = |error: serde_yaml::Error| {
        let location = error.location();
        WorkflowYamlError {
            path: relative_path.to_path_buf(),
            line: location.as_ref().map(serde_yaml::Location::line),
            column: location.as_ref().map(serde_yaml::Location::column),
            message: error.to_string(),
        }
    };
    // Validate raw YAML syntax first so indentation/scanner errors report the
    // offending token's exact line/column instead of an enclosing mapping's
    // start line when a duplicate key also occurs earlier in the document.
    serde_yaml::from_str::<serde::de::IgnoredAny>(content).map_err(to_error)?;
    serde_yaml::from_str::<serde_yaml::Value>(content).map_err(to_error)
}

/// Validate YAML syntax for a single workflow file, returning `InvalidWorkflow` on error.
pub fn validate_workflow_yaml(relative_path: &Path, content: &str) -> Option<AuditFinding> {
    if !is_yaml_workflow_path(relative_path) {
        return None;
    }
    parse_workflow_yaml(relative_path, content)
        .err()
        .map(WorkflowYamlError::into_finding)
}

pub(crate) fn validate_workflows(workflows: &[WorkflowFile]) -> Vec<AuditFinding> {
    workflows
        .iter()
        .filter_map(|workflow| validate_workflow_yaml(&workflow.relative_path, &workflow.content))
        .collect()
}

/// Whether `config` explicitly requests Simit-managed CI or workflow generation.
///
/// Delegated qualification (`[ci].qualified_by`) is handled separately and is
/// not treated as missing primary CI.
pub fn has_explicit_ci_config(config: &ProjectConfig) -> bool {
    if config.ci.qualified_by.is_some() {
        return false;
    }
    config.ci != CiConfig::default()
        || config.monorepo.is_some()
        || config.review.is_some()
        || config.review_policy.is_some()
        || config.prebuild.is_some()
}

/// Best-effort relative path of the repository's Simit configuration source.
pub fn detect_config_source(workspace_root: &Path) -> Option<PathBuf> {
    if workspace_root.join("simit.toml").is_file() {
        return Some(PathBuf::from("simit.toml"));
    }
    if let Ok(cargo_toml) = fs::read_to_string(workspace_root.join("Cargo.toml"))
        && cargo_toml.contains("metadata.simit")
    {
        return Some(PathBuf::from("Cargo.toml"));
    }
    if workspace_root.join("flake.nix").is_file() {
        return Some(PathBuf::from("flake.nix"));
    }
    None
}

/// Build an [`AuditFinding::ForgeMismatch`] when the repository's known hosting
/// forge disagrees with the CI target platform.
pub fn forge_mismatch_finding(
    forge: Option<&ForgeIdentity>,
    backend: CiBackend,
) -> Option<AuditFinding> {
    let identity = forge?;
    let forge_platform = identity.forge.as_platform()?;
    let target_platform = backend.platform();
    if forge_platform == target_platform {
        return None;
    }
    let target_provider = backend.provider();
    Some(AuditFinding::ForgeMismatch {
        forge: identity.forge,
        forge_host: identity.host.clone(),
        target_provider,
        target_platform,
        message: format!(
            "{}/{} CI target does not match hosting forge {} ({})",
            target_provider.as_str(),
            target_platform.as_str(),
            identity.forge.as_str(),
            identity.host
        ),
    })
}

/// Structured, typed diagnostic produced while auditing a repository's CI state.
///
/// Marked `#[non_exhaustive]` so parallel extensions (such as provenance-aware
/// revision drift variants) can be added cleanly without breaking external matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
#[non_exhaustive]
pub enum AuditFinding {
    /// An expected Simit-generated file is missing from the checkout, including
    /// when explicit CI configuration exists with zero generated workflows.
    MissingGeneratedFile { path: PathBuf },
    /// A committed YAML workflow file failed syntax parsing.
    InvalidWorkflow {
        path: PathBuf,
        #[serde(skip_serializing_if = "Option::is_none")]
        line: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        column: Option<usize>,
        message: String,
    },
    /// Project configuration could not be loaded or is not supported by the
    /// resolved CI target.
    UnsupportedConfig {
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<PathBuf>,
        message: String,
    },
    /// A generated file exists on disk, but its contents differ from what Simit
    /// would render today.
    Drift { path: PathBuf },
    /// A file carrying a Simit generated marker is no longer part of the
    /// expected generated file set.
    ExtraGeneratedFile { path: PathBuf },
    /// The repository's known hosting forge does not match the CI target platform.
    ForgeMismatch {
        forge: ForgeKind,
        forge_host: String,
        target_provider: CiProvider,
        target_platform: Platform,
        message: String,
    },
}

impl AuditFinding {
    /// Stable kebab-case discriminant matching the serialized `"kind"` tag.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::MissingGeneratedFile { .. } => "missing-generated-file",
            Self::InvalidWorkflow { .. } => "invalid-workflow",
            Self::UnsupportedConfig { .. } => "unsupported-config",
            Self::Drift { .. } => "drift",
            Self::ExtraGeneratedFile { .. } => "extra-generated-file",
            Self::ForgeMismatch { .. } => "forge-mismatch",
        }
    }

    /// Concise one-line human-readable rendering of this finding.
    pub fn display_summary(&self) -> String {
        match self {
            Self::InvalidWorkflow {
                path,
                line,
                column,
                message,
            } => match (line, column) {
                (Some(line), Some(column)) => {
                    format!("{}:{line}:{column}: {message}", path.display())
                }
                (Some(line), None) => format!("{}:{line}: {message}", path.display()),
                _ => format!("{}: {message}", path.display()),
            },
            Self::UnsupportedConfig { source, message } => match source {
                Some(source) => format!("{}: {message}", source.display()),
                None => message.clone(),
            },
            Self::MissingGeneratedFile { path }
            | Self::Drift { path }
            | Self::ExtraGeneratedFile { path } => path.display().to_string(),
            Self::ForgeMismatch { message, .. } => message.clone(),
        }
    }
}

/// Live comparison of generated CI files and structured diagnostics in one checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CiAudit {
    pub status: FeatureStatus,
    pub provider: Option<CiProvider>,
    pub platform: Option<String>,
    pub forge: Option<ForgeIdentity>,
    pub changed_files: Vec<PathBuf>,
    pub missing_files: Vec<PathBuf>,
    pub extra_generated_files: Vec<PathBuf>,
    pub findings: Vec<AuditFinding>,
}

/// Top-level JSON document emitted by `simit projects audit --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditReport {
    pub schema_version: u32,
    pub generator_version: String,
    pub projects: Vec<AuditProject>,
}

/// Per-project entry inside [`AuditReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditProject {
    pub path: Utf8PathBuf,
    pub name: Option<String>,
    pub applicable: bool,
    pub provider: Option<String>,
    pub ci_status: FeatureStatus,
    pub platform: Option<String>,
    pub forge: Option<ForgeIdentity>,
    pub changed_files: Vec<String>,
    pub missing_files: Vec<String>,
    pub extra_generated_files: Vec<String>,
    pub findings: Vec<AuditFinding>,
    pub regenerate_command: Option<String>,
    pub errors: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_forge_policy_matches_canix_definitions() {
        let policy = ForgePolicy::builtin();
        assert_eq!(policy.resolve_host("github.com"), ForgeKind::Github);
        assert_eq!(policy.resolve_host("GitHub.COM"), ForgeKind::Github);
        assert_eq!(policy.resolve_host("gitlab.com"), ForgeKind::Gitlab);
        assert_eq!(policy.resolve_host("codeberg.org"), ForgeKind::Forgejo);
        assert_eq!(policy.resolve_host("codefloe.com"), ForgeKind::Forgejo);
        assert_eq!(policy.resolve_host("codefloe.com:2222"), ForgeKind::Forgejo);
        assert_eq!(policy.resolve_host("git.example.com"), ForgeKind::Unknown);
    }

    #[test]
    fn forge_policy_overrides_extend_builtin_hosts() {
        let policy = ForgePolicy::with_hosts(BTreeMap::from([(
            "git.tartanoglu.com".to_owned(),
            ForgeKind::Forgejo,
        )]));
        assert_eq!(
            policy.resolve_host("git.tartanoglu.com"),
            ForgeKind::Forgejo
        );
        assert_eq!(policy.resolve_host("codefloe.com"), ForgeKind::Forgejo);
        assert_eq!(policy.resolve_host("github.com"), ForgeKind::Github);
    }

    #[test]
    fn parse_workflow_yaml_reports_line_column_and_error() {
        let malformed = "\
name: CI
on:
  push:
jobs:
  gate-harbor-ci:
    runs-on: ubuntu-24.04
permissions:
  contents: read

    steps:
      - name: Checkout
";
        let err = parse_workflow_yaml(Path::new(".github/workflows/ci.yaml"), malformed)
            .expect_err("malformed YAML must return a structured error");
        assert_eq!(err.path, PathBuf::from(".github/workflows/ci.yaml"));
        assert!(err.line.is_some(), "expected line number: {err:?}");
        assert!(err.column.is_some(), "expected column number: {err:?}");
        assert_ne!(err.message, "");
        assert_eq!(err.line, Some(10));
        assert_eq!(err.column, Some(10));
    }

    #[test]
    fn validate_workflow_yaml_skips_jsonnet() {
        assert_eq!(
            validate_workflow_yaml(
                Path::new(".crow/build.jsonnet"),
                "local x = [1, 2]; { a: x }"
            ),
            None
        );
    }

    #[test]
    fn audit_finding_serializes_with_kebab_kind_and_camel_fields() {
        let finding = AuditFinding::InvalidWorkflow {
            path: PathBuf::from(".github/workflows/ci.yaml"),
            line: Some(55),
            column: Some(5),
            message: "did not find expected key".to_owned(),
        };
        let value = serde_json::to_value(&finding).unwrap();
        assert_eq!(value["kind"], "invalid-workflow");
        assert_eq!(value["path"], ".github/workflows/ci.yaml");
        assert_eq!(value["line"], 55);
        assert_eq!(value["column"], 5);
        assert_eq!(value["message"], "did not find expected key");

        let round_trip: AuditFinding = serde_json::from_value(value).unwrap();
        assert_eq!(round_trip, finding);

        let mismatch = AuditFinding::ForgeMismatch {
            forge: ForgeKind::Forgejo,
            forge_host: "codefloe.com".to_owned(),
            target_provider: CiProvider::Actions,
            target_platform: Platform::Github,
            message: "mismatch".to_owned(),
        };
        let mismatch_json = serde_json::to_value(&mismatch).unwrap();
        assert_eq!(mismatch_json["kind"], "forge-mismatch");
        assert_eq!(mismatch_json["forgeHost"], "codefloe.com");
        assert_eq!(mismatch_json["targetProvider"], "actions");
        assert_eq!(mismatch_json["targetPlatform"], "github");
    }
}
