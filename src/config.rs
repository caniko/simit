//! Project-level simit configuration.
//!
//! Packager setting precedence is intentionally centralized here. For each
//! setting, the value comes from, in order:
//!
//! 1. The CLI flag, when provided.
//! 2. The corresponding simit project config field, when a project config
//!    source exists and the field is present.
//! 3. The Cargo package metadata fallback, where one exists.
//! 4. An error.
//!
//! Settings that have no Cargo fallback, such as `tap_url` and
//! `download_repo`, error if neither a CLI flag nor config value provides them.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value, value};

use crate::cli::{CiProvider, CrowWorkflowFormat, Platform, Runtime, WorkspaceStrategy};
use crate::user_config::validate_runner_label;
pub mod custody;

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    /// Workspace member that represents the project wherever one package is
    /// needed: README badges and package-manager metadata fallbacks. An
    /// explicit `--package` still wins. Unset, the alphabetically first
    /// workspace member is used.
    #[serde(default)]
    pub primary_package: Option<String>,
    #[serde(default)]
    pub review_policy: Option<crate::render::review_policy::Config>,
    #[serde(default)]
    pub monorepo: Option<crate::monorepo::Config>,
    #[serde(default)]
    pub review: Option<crate::review::generation::Config>,
    #[serde(default)]
    pub prebuild: Option<PrebuildConfig>,
    #[serde(default)]
    pub release: ReleaseConfig,
    #[serde(default)]
    pub flake: FlakeConfig,
    #[serde(default)]
    pub ci: CiConfig,
    #[serde(default)]
    pub homebrew: Option<HomebrewConfig>,
    #[serde(default)]
    pub chocolatey: Option<ChocolateyConfig>,
    #[serde(default)]
    pub scoop: Option<ScoopConfig>,
    #[serde(default)]
    pub aur: Option<AurConfig>,
    #[serde(default)]
    pub copr: Option<CoprConfig>,
    #[serde(default)]
    pub apt: Option<AptConfig>,
    #[serde(default)]
    pub flatpak: Option<FlatpakConfig>,
    #[serde(default)]
    pub winget: Option<WingetConfig>,
    #[serde(default)]
    pub vscode: Option<VscodeConfig>,
    #[serde(default)]
    pub jetbrains: Option<JetbrainsConfig>,
}

/// `[vscode]` — publish a VS Code/Open VSX extension from Forgejo or GitHub CI.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VscodeConfig {
    /// Extension package directory, relative to the repository root.
    #[serde(default = "default_vscode_extension_dir")]
    pub extension_dir: String,
    /// Optional runner override. Defaults to the release runner on Forgejo and
    /// to a GitHub-hosted runner on GitHub.
    #[serde(default)]
    pub runner: Option<String>,
    /// Codeberg `<owner>/<repo>` receiving release assets. Forgejo only: on
    /// GitHub the channel uploads to the tag's GitHub release instead.
    #[serde(default)]
    pub codeberg_repo: Option<String>,
    /// REST API base URL.
    #[serde(default = "default_codeberg_api_base")]
    pub codeberg_api_base: String,
    /// Actions secret exposed as `CODEBERG_TOKEN`.
    #[serde(default = "default_codeberg_token_secret")]
    pub codeberg_token_secret: String,
    /// Source used for Marketplace/Open VSX PATs.
    #[serde(default)]
    pub pat_source: VscodePatSource,
    /// Runner file-env variable pointing at the VS Code Marketplace PAT file.
    #[serde(default = "default_vscode_vsce_pat_file_env")]
    pub vsce_pat_file_env: String,
    /// Runner file-env variable pointing at the Open VSX PAT file.
    #[serde(default = "default_vscode_ovsx_pat_file_env")]
    pub ovsx_pat_file_env: String,
    /// Actions secret containing the VS Code Marketplace PAT.
    #[serde(default = "default_vscode_vsce_pat_secret")]
    pub vsce_pat_secret: String,
    /// Actions secret containing the Open VSX PAT.
    #[serde(default = "default_vscode_ovsx_pat_secret")]
    pub ovsx_pat_secret: String,
    /// GitHub Actions environment that gates the publish job and holds the
    /// secrets it reads.
    #[serde(default = "default_marketplace_environment")]
    pub environment: String,
    /// Command that packages release assets. `$VERSION` contains the tag version.
    #[serde(default = "default_vscode_package_command")]
    pub package_command: String,
    /// Optional Cargo package whose version must match the release tag.
    #[serde(default)]
    pub cargo_package: Option<String>,
    /// Project-specific checks/build commands run before packaging/publishing.
    #[serde(default)]
    pub prepublish_commands: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum VscodePatSource {
    FileEnv,
    ActionsSecret,
    #[default]
    Both,
}

fn default_vscode_extension_dir() -> String {
    "vscode".to_owned()
}

fn default_vscode_vsce_pat_file_env() -> String {
    "VSCE_PAT_FILE".to_owned()
}

fn default_vscode_ovsx_pat_file_env() -> String {
    "OVSX_PAT_FILE".to_owned()
}

fn default_vscode_vsce_pat_secret() -> String {
    "VSCE_PAT".to_owned()
}

fn default_vscode_ovsx_pat_secret() -> String {
    "OVSX_PAT".to_owned()
}

fn default_marketplace_environment() -> String {
    "simit-marketplace".to_owned()
}

fn default_vscode_package_command() -> String {
    "nix run .#package-release-assets -- \"$VERSION\"".to_owned()
}

/// `[jetbrains]` — publish an `IntelliJ` Platform plugin from Forgejo or GitHub CI.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct JetbrainsConfig {
    #[serde(default = "default_jetbrains_plugin_dir")]
    pub plugin_dir: String,
    pub plugin_xml_id: String,
    #[serde(default = "default_jetbrains_package_installable")]
    pub package_installable: String,
    #[serde(default)]
    pub runner: Option<String>,
    #[serde(default)]
    pub cargo_package: Option<String>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub credential_source: JetbrainsCredentialSource,
    /// GitHub Actions environment that gates the publish job and holds the
    /// secrets it reads.
    #[serde(default = "default_marketplace_environment")]
    pub environment: String,
    #[serde(default = "default_jetbrains_marketplace_token_file_env")]
    pub marketplace_token_file_env: String,
    #[serde(default = "default_jetbrains_certificate_chain_file_env")]
    pub certificate_chain_file_env: String,
    #[serde(default = "default_jetbrains_private_key_file_env")]
    pub private_key_file_env: String,
    #[serde(default = "default_jetbrains_private_key_password_file_env")]
    pub private_key_password_file_env: String,
    #[serde(default = "default_jetbrains_marketplace_token_secret")]
    pub marketplace_token_secret: String,
    #[serde(default = "default_jetbrains_certificate_chain_secret")]
    pub certificate_chain_secret: String,
    #[serde(default = "default_jetbrains_private_key_secret")]
    pub private_key_secret: String,
    #[serde(default = "default_jetbrains_private_key_password_secret")]
    pub private_key_password_secret: String,
    #[serde(default)]
    pub prepublish_commands: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum JetbrainsCredentialSource {
    FileEnv,
    ActionsSecret,
    #[default]
    Both,
}

fn default_jetbrains_plugin_dir() -> String {
    "pkl-lsp-jetbrains".to_owned()
}
fn default_jetbrains_package_installable() -> String {
    ".#jetbrains-plugin".to_owned()
}
fn default_jetbrains_marketplace_token_file_env() -> String {
    "JETBRAINS_MARKETPLACE_TOKEN_FILE".to_owned()
}
fn default_jetbrains_certificate_chain_file_env() -> String {
    "JETBRAINS_CERTIFICATE_CHAIN_FILE".to_owned()
}
fn default_jetbrains_private_key_file_env() -> String {
    "JETBRAINS_PRIVATE_KEY_FILE".to_owned()
}
fn default_jetbrains_private_key_password_file_env() -> String {
    "JETBRAINS_PRIVATE_KEY_PASSWORD_FILE".to_owned()
}
fn default_jetbrains_marketplace_token_secret() -> String {
    "JETBRAINS_MARKETPLACE_TOKEN".to_owned()
}
fn default_jetbrains_certificate_chain_secret() -> String {
    "JETBRAINS_CERTIFICATE_CHAIN".to_owned()
}
fn default_jetbrains_private_key_secret() -> String {
    "JETBRAINS_PRIVATE_KEY".to_owned()
}
fn default_jetbrains_private_key_password_secret() -> String {
    "JETBRAINS_PRIVATE_KEY_PASSWORD".to_owned()
}

/// `[flatpak]` — open a Flathub manifest-update PR on stable releases.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FlatpakConfig {
    /// GitHub `flathub/<app-id>` repository.
    pub repo: String,
    /// Flatpak application id.
    pub app_id: String,
    /// Manifest files copied into the Flathub PR.
    #[serde(default)]
    pub manifest_files: Vec<String>,
    /// Base branch the PR targets.
    #[serde(default = "default_flatpak_base_branch")]
    pub base_branch: String,
    /// CI secret holding the GitHub PAT.
    #[serde(default = "default_flathub_token_secret")]
    pub token_secret: String,
}

fn default_flatpak_base_branch() -> String {
    "master".to_owned()
}

fn default_flathub_token_secret() -> String {
    "FLATHUB_TOKEN".to_owned()
}

/// `[winget]` — submit a winget-pkgs manifest PR on stable releases.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WingetConfig {
    /// winget `PackageIdentifier`, e.g. `Caniko.Modde`.
    pub package_id: String,
    /// Codeberg/GitHub `<owner>/<repo>` for the installer download URL.
    pub download_repo: String,
    /// Windows zip file name with a literal `{version}` placeholder, used as the
    /// installer URL, e.g. `modde-{version}-x86_64-windows.zip`.
    pub zip_archive: String,
    /// Windows ARM64 zip file name with a literal `{version}` placeholder; when
    /// set, the installer manifest gets a second `Architecture: arm64` installer.
    #[serde(default)]
    pub arm64_zip_archive: Option<String>,
    /// CI secret holding the GitHub PAT.
    #[serde(default = "default_winget_token_secret")]
    pub token_secret: String,
    /// First-submission manifest `Publisher`; defaults to the `package_id`
    /// segment before the first `.`.
    #[serde(default)]
    pub publisher: Option<String>,
    /// First-submission manifest `PackageName`; defaults to the `package_id`
    /// remainder after the first `.`.
    #[serde(default)]
    pub package_name: Option<String>,
    /// SPDX or free-text `License`; defaults to Cargo `license`.
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub license_url: Option<String>,
    /// `ShortDescription`; defaults to Cargo `description`.
    #[serde(default)]
    pub short_description: Option<String>,
    /// `PackageUrl`; defaults to Cargo `homepage`.
    #[serde(default)]
    pub homepage: Option<String>,
    /// Path of the executable inside the zip; defaults to `<cargo name>.exe`.
    #[serde(default)]
    pub binary: Option<String>,
    /// Portable command alias; defaults to the Cargo package name.
    #[serde(default)]
    pub command: Option<String>,
    /// winget `PackageIdentifier`s the installer depends on, e.g. `astral-sh.uv`.
    /// Written as `Dependencies.PackageDependencies` in the installer manifest.
    #[serde(default)]
    pub dependencies: Vec<String>,
    /// Nested installer files of the zip. When non-empty they replace the single
    /// `binary`/`command` entry, one `NestedInstallerFiles` item per file.
    #[serde(default)]
    pub files: Vec<WingetFile>,
}

/// One `[[winget.files]]` entry: a portable executable inside the zip.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WingetFile {
    /// Path of the executable inside the zip (`RelativeFilePath`).
    pub path: String,
    /// `PortableCommandAlias`; omitted when unset (winget then links the file
    /// name).
    #[serde(default)]
    pub alias: Option<String>,
}

/// winget-pkgs `ShortDescription` schema bounds.
fn winget_short_description_fits(description: &str) -> bool {
    (3..=256).contains(&description.chars().count())
}

fn default_winget_token_secret() -> String {
    "WINGET_PAT".to_owned()
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FlakeConfig {
    #[serde(default)]
    pub scope: Option<FlakeScope>,
    #[serde(default)]
    pub mode: FlakeMode,
    #[serde(default)]
    pub backend: FlakeBackend,
    #[serde(default = "default_toolchain_binding")]
    pub toolchain_binding: String,
    #[serde(default = "default_crane_lib_binding")]
    pub crane_lib_binding: String,
    #[serde(default = "default_package_binding")]
    pub package_binding: String,
    #[serde(default = "default_true")]
    pub formatter_output: bool,
    #[serde(default = "default_true")]
    pub formatting_check: bool,
    #[serde(default = "default_true")]
    pub pre_commit_shell_hook: bool,
    #[serde(default)]
    pub expected_outputs: FlakeExpectedOutputs,
    /// Generated pre-commit components. An empty list keeps language-based
    /// auto-detection for backwards compatibility.
    #[serde(default)]
    pub components: Vec<FlakeComponent>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum FlakeComponent {
    Treefmt,
    CargoFmt,
    CargoClippy,
    CargoMsrv,
    CargoAudit,
    CargoDeny,
    NixFlakeCheck,
    UvRuffFormat,
    UvMypy,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum FlakeScope {
    HooksOnly,
    Full,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FlakeMode {
    #[default]
    Canonical,
    Custom,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum FlakeBackend {
    #[default]
    RustCrane,
    PyHarbor,
    Generic,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FlakeExpectedOutputs {
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub apps: Vec<String>,
    #[serde(default)]
    pub dev_shells: Vec<String>,
    #[serde(default)]
    pub checks: Vec<String>,
    #[serde(default)]
    pub top_level: Vec<String>,
}

impl Default for FlakeConfig {
    fn default() -> Self {
        Self {
            scope: None,
            mode: FlakeMode::Canonical,
            backend: FlakeBackend::RustCrane,
            toolchain_binding: default_toolchain_binding(),
            crane_lib_binding: default_crane_lib_binding(),
            package_binding: default_package_binding(),
            formatter_output: true,
            formatting_check: true,
            pre_commit_shell_hook: true,
            expected_outputs: FlakeExpectedOutputs::default(),
            components: Vec::new(),
        }
    }
}

fn default_toolchain_binding() -> String {
    "rustToolchain".to_owned()
}

fn default_crane_lib_binding() -> String {
    "craneLib".to_owned()
}

fn default_package_binding() -> String {
    "package".to_owned()
}

/// Declarative required integration gate for project-owned custom flakes.
///
/// A gate has a stable `id`, one explicit shell command `run` (a `nix run`,
/// `nix build`, or `nix flake check` invocation for flake targets), a bounded
/// `timeout_minutes`, and scoped `env`. Gates render as dedicated CI jobs and
/// as prerequisite jobs in the coordinated publish workflow, so a gate failure
/// blocks publication of the exact signed revision. Gate setup must live in
/// `run`/`env`, never in global `[ci].extra_setup`, so publishing and artifact
/// jobs do not inherit test-only services or credentials.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RequiredGate {
    pub id: String,
    pub run: String,
    pub secret: Option<String>,
    /// Omit to retain the enclosing CI or release job's setup.
    pub runtime: Option<GateRuntime>,
    #[serde(default = "default_gate_timeout_minutes")]
    pub timeout_minutes: u64,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Optional evidence retained by GitHub Actions even when the gate fails.
    #[serde(default)]
    pub artifacts: Option<RequiredGateArtifacts>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GateRuntime {
    Nix,
    Cargo,
    Shell,
}

impl GateRuntime {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Nix => "nix",
            Self::Cargo => "cargo",
            Self::Shell => "shell",
        }
    }
}

impl From<Runtime> for GateRuntime {
    fn from(runtime: Runtime) -> Self {
        match runtime {
            Runtime::Nix => Self::Nix,
            Runtime::Cargo => Self::Cargo,
        }
    }
}

/// A `[ci].local_gate_steps` entry: a local-only check, such as a browser
/// suite no hosted CI runs, appended to `scripts/ci-local.sh`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LocalGateStep {
    pub name: String,
    pub run: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RequiredGateArtifacts {
    pub name: String,
    pub paths: Vec<String>,
    #[serde(default = "default_gate_artifact_retention_days")]
    pub retention_days: u64,
}

/// Shell for a `[[ci.target_smokes]]` command.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TargetSmokeShell {
    #[default]
    Bash,
    Pwsh,
}

impl TargetSmokeShell {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Pwsh => "pwsh",
        }
    }
}

/// `[[ci.target_smokes]]`: build a Nix installable on the Linux CI runner,
/// then run a command against the built output on a real target-OS runner
/// (Windows, macOS). Renders a build job and a required smoke job per entry
/// in `target-smokes.yaml` (GitHub Actions only).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TargetSmoke {
    pub id: String,
    /// Installable built with `nix build` on the Linux CI runner.
    pub nix_build: String,
    /// Runner label the smoke command runs on.
    pub runner: String,
    #[serde(default)]
    pub shell: TargetSmokeShell,
    /// Single-line command run from the checked-out repository.
    pub run: String,
    #[serde(default = "default_gate_timeout_minutes")]
    pub timeout_minutes: u64,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Evidence uploaded even when the smoke fails.
    #[serde(default)]
    pub artifacts: Option<RequiredGateArtifacts>,
}

/// `[[ci.native_tests]]`: run `cargo test` natively (no Nix) on a hosted
/// runner such as `windows-2025`. Renders one job per entry in
/// `native-tests.yaml` (GitHub Actions only).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NativeTest {
    pub id: String,
    /// Runner label the tests run on.
    pub runner: String,
    /// Arguments after `cargo test`.
    #[serde(default = "default_native_test_args")]
    pub args: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_native_test_timeout_minutes")]
    pub timeout_minutes: u64,
    /// Rust toolchain; defaults to the `rust-toolchain.toml` channel, else `stable`.
    #[serde(default)]
    pub toolchain: Option<String>,
    /// Shell commands (bash) run once before `cargo test`, after the toolchain
    /// install, e.g. to fetch a pinned driver. They can export variables to the
    /// test step through `$GITHUB_ENV`.
    #[serde(default)]
    pub setup: Option<String>,
}

/// Minutes the `setup` step may take; the job limit grows by the same amount.
pub(crate) const NATIVE_TEST_SETUP_MINUTES: u64 = 15;

fn default_native_test_args() -> String {
    "--workspace --locked".to_owned()
}

fn default_native_test_timeout_minutes() -> u64 {
    60
}

fn default_gate_artifact_retention_days() -> u64 {
    7
}

fn default_gate_timeout_minutes() -> u64 {
    30
}

/// Hosted and trusted crate releases run inherited gates serially. Explicit
/// runtimes use separate jobs and do not consume the shared job's budget.
pub(crate) fn required_gate_job_timeout(gates: &[RequiredGate], base: u64) -> u64 {
    gates
        .iter()
        .filter(|gate| gate.runtime.is_none())
        .fold(base, |budget, gate| {
            budget
                .saturating_add(gate.timeout_minutes)
                .saturating_add(if gate.artifacts.is_some() { 5 } else { 0 })
        })
}

pub(crate) fn validate_required_gate_job_budget(gates: &[RequiredGate], base: u64) -> Result<()> {
    if required_gate_job_timeout(gates, base) > 360 {
        bail!(
            "required gates need a shared publishing job budget of at most 360 minutes: {base} minutes for the job's own steps plus all gate timeouts and 5 minutes per artifact upload"
        );
    }
    Ok(())
}

pub(crate) fn validate_required_gate_artifact_expressions(
    artifacts: &RequiredGateArtifacts,
) -> Result<()> {
    for mut input in
        std::iter::once(artifacts.name.as_str()).chain(artifacts.paths.iter().map(String::as_str))
    {
        while let Some((_, body)) = input.split_once("${{") {
            let (expression, remainder) = github_expression(body)
                .context("required gate artifacts must use complete GitHub expressions")?;
            input = remainder;
            // Upload actions intentionally do not inherit candidate step environments.
            // Ignore string literals and properties of other contexts (e.g. vars.env).
            let references_env = expression.split('\'').step_by(2).any(|part| {
                let part = part.to_ascii_lowercase();
                part.match_indices("env").any(|(index, _)| {
                    let before = &part[..index];
                    let after = &part[index + 3..];
                    !before.ends_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_')
                        && !before.trim_end().ends_with('.')
                        && !after.starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_')
                })
            });
            if references_env {
                bail!(
                    "required gate artifact expressions must not reference env; use literal paths or runner, github or vars contexts instead of step-local environment values"
                );
            }
        }
    }
    Ok(())
}

// Expression terminators/openers inside quoted literals are data, not syntax.
// GitHub escapes a single quote inside its string literals by doubling it.
pub(crate) fn github_expression(body: &str) -> Option<(&str, &str)> {
    let bytes = body.as_bytes();
    let mut quoted = false;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\'' {
            if quoted && bytes.get(index + 1) == Some(&b'\'') {
                index += 2;
                continue;
            }
            quoted = !quoted;
        }
        if !quoted && bytes[index..].starts_with(b"}}") {
            return Some((&body[..index], &body[index + 2..]));
        }
        index += 1;
    }
    None
}

/// Workspace crates.io publishing strategy.
#[derive(Debug, Clone, Copy, Default, Deserialize, clap::ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PublishStrategy {
    /// One independent `publish-crate-<name>.yaml` per publishable member
    /// (historical behavior, no cross-crate ordering).
    #[default]
    Members,
    /// One coordinated `publish-workspace.yaml` that publishes prerequisites
    /// before dependents in release-plan order (GitHub Actions only in v1).
    Coordinated,
    /// Release PRs, versioning, changelogs and publication through release-plz.
    ReleasePlz,
}

impl PublishStrategy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Members => "members",
            Self::Coordinated => "coordinated",
            Self::ReleasePlz => "release-plz",
        }
    }
}

/// Credentials for release-plz; values name GitHub secrets/variables, never keys.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ReleasePlzConfig {
    pub token_secret: String,
    pub app_id_variable: Option<String>,
    pub app_private_key_secret: Option<String>,
    pub registry_token_secret: String,
    pub signing_key_secret: String,
    pub signing_passphrase_secret: String,
}

impl Default for ReleasePlzConfig {
    fn default() -> Self {
        Self {
            token_secret: "RELEASE_PLZ_TOKEN".into(),
            app_id_variable: None,
            app_private_key_secret: None,
            registry_token_secret: "CRATES_IO_API_TOKEN".into(),
            signing_key_secret: "RELEASE_PLZ_GPG_PRIVATE_KEY".into(),
            signing_passphrase_secret: "RELEASE_PLZ_GPG_PASSPHRASE".into(),
        }
    }
}

/// An immutable GitHub commit pin for Simit's Nix setup composite action.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(try_from = "String")]
pub struct NixSetupActionRef(String);

impl TryFrom<String> for NixSetupActionRef {
    type Error = anyhow::Error;

    fn try_from(revision: String) -> Result<Self> {
        if revision.len() != 40
            || !revision
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            bail!("[ci].nix_setup_action_ref must be a 40-character lowercase Git revision");
        }
        Ok(Self(revision))
    }
}

impl NixSetupActionRef {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Versioned logical runner profile for GitHub Actions + Nix CI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunnerProfile {
    CanixK8sV1,
}

impl RunnerProfile {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CanixK8sV1 => "canix-k8s-v1",
        }
    }
}

/// Workflow fan-out consolidation mode for `[ci].runner_profile = "canix-k8s-v1"`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum K8sConsolidation {
    /// Phase 1 cutover: preserve exact filenames, displayed job names, and
    /// matrix dimensions while migrating runner placement.
    #[default]
    PlacementOnly,
    /// Phase 2 fan-out collapse: 1 Linux Rust qualification job + bounded
    /// Nix groups (`max_parallel = 1`) with formal gate-equivalence proof.
    Consolidated,
}

impl K8sConsolidation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PlacementOnly => "placement-only",
            Self::Consolidated => "consolidated",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "These fields mirror independent settings in the serialized configuration"
)]
pub struct CiConfig {
    #[serde(default)]
    pub provider: Option<CiProvider>,
    #[serde(default)]
    pub platform: Option<Platform>,
    #[serde(default)]
    pub runtime: Option<Runtime>,
    /// Opt in to the Simit-hosted installer in generated GitHub workflows.
    #[serde(default)]
    pub nix_setup_action_ref: Option<NixSetupActionRef>,
    #[serde(default)]
    pub runner: Option<String>,
    /// Native GitHub-hosted runner label for each Nix system in a flake-only
    /// workflow. When set, Nix-only GitHub CI is rendered as a native matrix
    /// instead of evaluating every system from one runner.
    #[serde(default)]
    pub nix_system_runners: BTreeMap<String, String>,
    #[serde(default)]
    pub windows_runner: Option<String>,
    /// Opt-in versioned logical runner profile (`"canix-k8s-v1"`), valid
    /// strictly for GitHub Actions + Nix.
    #[serde(default)]
    pub runner_profile: Option<RunnerProfile>,
    /// Phase 1 (`"placement-only"`) vs Phase 2 (`"consolidated"`) K8s
    /// workflow consolidation mode; defaults to `"placement-only"`.
    #[serde(default)]
    pub k8s_consolidation: Option<K8sConsolidation>,
    /// Allow untrusted PR/fork/non-protected CPU jobs without secrets to route
    /// to the disposable tainted `canix-k8s-public-v1` pool when
    /// `vars.CANIX_K8S_PUBLIC_V1_ENABLED == 'true'`. Default false.
    #[serde(default)]
    pub allow_public_k8s_pool: bool,
    #[serde(default)]
    pub workspace: bool,
    /// Project-owned command that replaces Simit's generic Cargo lane.
    /// Nix validation remains enabled separately by default.
    #[serde(default)]
    pub check_command: Option<String>,
    /// Run `nix flake check` alongside a project Cargo command in Nix CI.
    #[serde(default)]
    pub nix_flake_check: Option<bool>,
    /// Start Rust, flake evaluation and optional realization independently.
    #[serde(default)]
    pub independent_lanes: bool,
    /// Opt-in single-pass non-bailing CI qualification mode: removes unrelated
    /// fail-fast gating across independent checks, adds `--no-fail-fast` to
    /// Rust test runners, and enforces a fail-closed terminal summary/report.
    #[serde(default)]
    pub single_pass: bool,
    /// Retain independent GitHub Rust CI push and PR originals, including aggregate CI.
    #[serde(default)]
    pub separate_events: bool,
    /// Branch push filters for language CI; empty preserves all branch pushes.
    #[serde(default)]
    pub push_branches: Vec<String>,
    #[serde(default)]
    pub workspace_strategy: WorkspaceStrategy,
    #[serde(default)]
    pub exclude_packages: Vec<String>,
    #[serde(default)]
    pub package_features: BTreeMap<String, Vec<String>>,
    pub clippy_all_targets: Option<bool>,
    #[serde(default)]
    pub format_all_rust_files: bool,
    #[serde(default)]
    pub format_excludes: Vec<String>,
    /// Crate publisher ownership; release-plz is selected during supported new
    /// GitHub Actions initialization. Existing configurations retain Members.
    #[serde(default)]
    pub publish_strategy: PublishStrategy,
    #[serde(default)]
    pub release_plz: ReleasePlzConfig,
    #[serde(default)]
    pub packages: Vec<String>,
    /// Nix installables that must be built by generated hosted-runner jobs.
    /// Values are passed to `nix build --no-link` unchanged.
    #[serde(default)]
    pub nix_builds: Vec<String>,
    /// Options scoped to the hosted Nix installable matrix, never release jobs.
    #[serde(default)]
    pub nix_build: NixBuildConfig,
    /// Completion-driven capture of enrolled original CI producers.
    #[serde(default)]
    pub custody: Option<custody::Config>,
    /// CI-only substituters; omitted configurations retain release-cache defaults.
    #[serde(default)]
    pub cache: Option<NixCiCacheConfig>,
    /// Additional required integration gates (e.g. `nix run .#test-gel`).
    /// Rendered as dedicated required jobs; failures block publication.
    #[serde(default)]
    pub required_gates: Vec<RequiredGate>,
    /// Gates rendered into `manual-gates.yaml`, triggered only by
    /// `workflow_dispatch`: generated and drift-checked, but never run on
    /// push/PR and never prerequisites of publication.
    #[serde(default)]
    pub manual_gates: Vec<RequiredGate>,
    /// Nix-cross-built artifacts smoke-tested on real target-OS runners.
    #[serde(default)]
    pub target_smokes: Vec<TargetSmoke>,
    /// Native `cargo test` runs on hosted runners (e.g. Windows).
    #[serde(default)]
    pub native_tests: Vec<NativeTest>,
    /// Whether generated Rust checks should pass `--all-features`.
    #[serde(default)]
    pub all_features: Option<bool>,
    /// Limit Rust tests to libraries, or binary unit tests when no library is selected.
    #[serde(default)]
    pub unit_tests_only: bool,
    #[serde(default)]
    pub with_nextest: bool,
    /// Cache the Nix-runtime Cargo registry and workspace target directory.
    #[serde(default)]
    pub with_nix_cargo_cache: bool,
    #[serde(default)]
    pub with_msrv: bool,
    #[serde(default)]
    pub with_audit: bool,
    #[serde(default)]
    pub with_deny: bool,
    #[serde(default)]
    pub with_docs: bool,
    /// Also generate `scripts/ci-local.sh`, the CI checks runnable locally.
    #[serde(default)]
    pub local_gate: bool,
    /// Project-owned commands the local gate runs after the derived CI steps.
    #[serde(default)]
    pub local_gate_steps: Vec<LocalGateStep>,
    #[serde(default)]
    pub with_artifacts: bool,
    #[serde(default)]
    pub with_pypi_publish: bool,
    #[serde(default)]
    pub pypi_token_secret: Option<String>,
    #[serde(default)]
    pub pypi_trusted_publishing: bool,
    #[serde(default)]
    pub publish_crates: bool,
    #[serde(default)]
    pub extra_setup: Vec<String>,
    #[serde(default)]
    pub extra_env: BTreeMap<String, String>,
    /// Project-owned workflow templates, keyed by generated workflow path.
    #[serde(default)]
    pub workflow_templates: BTreeMap<String, String>,
    /// Literal values substituted for `@simit(name)@` in workflow templates.
    #[serde(default)]
    pub workflow_variables: BTreeMap<String, String>,
    #[serde(default)]
    pub required_secrets: Vec<String>,
    #[serde(default)]
    pub required_env: Vec<String>,
    #[serde(default)]
    pub om_ci: bool,
    #[serde(default)]
    pub om_ci_augment: bool,
    #[serde(default)]
    pub omnix_ref: Option<String>,
    #[serde(default)]
    pub pages: Option<CodebergPagesConfig>,
    #[serde(default)]
    pub step_runners: BTreeMap<String, String>,
    /// Workflow components. Rust/Nix CI uses these to select flake validation;
    /// Cargo checks retain their feature and package selectors. An empty list
    /// selects the complete project-appropriate default set.
    #[serde(default)]
    pub components: Vec<CiComponent>,
    #[serde(default)]
    pub crow: CrowCiConfig,
    /// GitHub `owner/repo` of the superproject that qualifies this repository.
    /// When set, simit generates only publication workflows (Pages) here and
    /// treats simit-owned qualification workflows as obsolete.
    #[serde(default)]
    pub qualified_by: Option<String>,
}

impl CiConfig {
    pub(crate) fn validate_effective_backend(
        &self,
        provider: CiProvider,
        platform: Platform,
    ) -> Result<()> {
        self.validate_required_gate_artifacts_backend(provider, platform)?;
        if (provider != CiProvider::Actions || platform != Platform::Github)
            && self
                .manual_gates
                .iter()
                .any(|gate| gate.artifacts.is_some())
        {
            bail!("manual gate artifacts require the effective GitHub Actions backend");
        }
        if provider == CiProvider::Crow
            && let Some(gate) = self
                .required_gates
                .iter()
                .find(|gate| gate.runtime.is_some())
        {
            bail!(
                "Crow CI does not support runtime overrides for required gate `{}`; use an Actions backend",
                gate.id
            );
        }
        if !self.manual_gates.is_empty()
            && provider != CiProvider::Crow
            && (provider != CiProvider::Actions || platform != Platform::Github)
        {
            bail!("[[ci.manual_gates]] requires Crow or GitHub Actions");
        }
        if provider != CiProvider::Crow
            && self.manual_gates.iter().any(|gate| gate.secret.is_some())
        {
            bail!("[[ci.manual_gates]].secret requires Crow");
        }
        if !self.target_smokes.is_empty()
            && (provider != CiProvider::Actions || platform != Platform::Github)
        {
            bail!("[[ci.target_smokes]] requires the effective GitHub Actions backend");
        }
        if !self.native_tests.is_empty()
            && (provider != CiProvider::Actions || platform != Platform::Github)
        {
            bail!("[[ci.native_tests]] requires the effective GitHub Actions backend");
        }
        if self.separate_events && !self.push_branches.is_empty() {
            bail!(
                "[ci].push_branches cannot filter explicitly retained separate_events producers; migrate event evidence and policy together"
            );
        }
        if !self.push_branches.is_empty()
            && (provider != CiProvider::Actions || platform != Platform::Github)
        {
            bail!("[ci].push_branches requires the effective GitHub Actions backend");
        }
        if self.separate_events && (provider != CiProvider::Actions || platform != Platform::Github)
        {
            bail!("[ci].separate_events requires the effective GitHub Actions backend");
        }
        if (self.independent_lanes || self.nix_build != NixBuildConfig::default())
            && (provider != CiProvider::Actions || platform != Platform::Github)
        {
            if self.independent_lanes {
                bail!("independent_lanes requires the effective GitHub Actions backend");
            }
            bail!(
                "[ci.nix_build] options require GitHub Actions (effective GitHub Actions backend)"
            );
        }
        if self.runner_profile.is_some()
            && (provider != CiProvider::Actions || platform != Platform::Github)
        {
            bail!("[ci].runner_profile requires GitHub Actions with runtime = \"nix\"");
        }
        Ok(())
    }

    pub fn effective_k8s_consolidation(&self) -> K8sConsolidation {
        self.k8s_consolidation.unwrap_or_default()
    }

    pub fn k8s_profile_context(&self) -> Option<crate::render::ci::k8s_profile::K8sProfileContext> {
        self.runner_profile.map(|profile| {
            crate::render::ci::k8s_profile::K8sProfileContext::new(
                profile,
                self.effective_k8s_consolidation(),
                self.allow_public_k8s_pool,
            )
        })
    }

    pub(crate) fn validate_required_gate_artifacts_backend(
        &self,
        provider: CiProvider,
        platform: Platform,
    ) -> Result<()> {
        if (provider != CiProvider::Actions || platform != Platform::Github)
            && self
                .required_gates
                .iter()
                .any(|gate| gate.artifacts.is_some())
        {
            bail!("required gate artifacts require the effective GitHub Actions backend");
        }
        Ok(())
    }

    pub(crate) fn validate_format_runtime(&self, runtime: Runtime) -> Result<()> {
        if self.format_all_rust_files && runtime == Runtime::Nix {
            bail!("[ci].format_all_rust_files requires runtime = \"cargo\"");
        }
        Ok(())
    }

    /// Shared by Nix-only generation and drift auditing. Call after CLI overrides
    /// so an explicit false can disable a configured unsupported option.
    pub(crate) fn validate_nix_only_language_options(&self) -> Result<()> {
        self.validate_format_runtime(Runtime::Nix)?;
        if self.separate_events {
            bail!("[ci].separate_events requires Rust language CI");
        }
        if self.independent_lanes {
            bail!("[ci].independent_lanes requires Rust language CI");
        }
        for (name, enabled) in [
            ("with_nextest", self.with_nextest),
            ("with_nix_cargo_cache", self.with_nix_cargo_cache),
            ("with_msrv", self.with_msrv),
            ("with_audit", self.with_audit),
            ("with_deny", self.with_deny),
            ("with_docs", self.with_docs),
            ("with_artifacts", self.with_artifacts),
            ("with_pypi_publish", self.with_pypi_publish),
        ] {
            if enabled {
                bail!(
                    "[ci].{name} / --{} is not supported for Nix-only CI; disable it explicitly or use language CI",
                    name.replace('_', "-")
                );
            }
        }
        if self.check_command.is_some() || self.nix_flake_check == Some(false) {
            bail!(
                "[ci].check_command and nix_flake_check=false require Rust language CI; use [ci].components for Nix-only checks"
            );
        }
        if !self.required_gates.is_empty() || !self.manual_gates.is_empty() {
            bail!("[[ci.required_gates]] requires Rust language CI; use Nix installables instead");
        }
        Ok(())
    }
}

/// `[ci.nix_build]` — opt-in GitHub-hosted qualification and evidence capture.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "These fields mirror independent settings in the serialized configuration"
)]
pub struct NixBuildConfig {
    /// Emit just the declared installable matrix, including for language projects.
    pub only: bool,
    /// Preserve independent push and PR producers instead of coalescing their runs.
    pub separate_events: bool,
    /// Branch push filters for this matrix; empty preserves all branch pushes.
    pub push_branches: Vec<String>,
    /// Opt into tag pushes alongside all branch pushes; preserve pattern order.
    pub push_tags: Vec<String>,
    /// Partition all declared installables into jobs sharing a Nix store.
    pub groups: BTreeMap<String, Vec<String>>,
    /// Require every discovered check on these systems to have a group owner.
    pub check_systems: Vec<String>,
    /// Unselected local build inputs; transport includes every derivation output.
    pub dependency_installables: Vec<String>,
    /// Bound the uncompressed transported closure; defaults to 2048 MiB.
    pub dependency_max_mib: Option<u64>,
    /// Always re-execute selected qualification derivations, including cache hits.
    pub fresh_installables: Vec<String>,
    /// Heavy local build inputs reused across runs through the GitHub Actions cache.
    pub cache_installables: Vec<String>,
    /// Committed grouped-engine revision for runs without repository variables,
    /// such as fork pull requests; `vars.SIMIT_CI_ENGINE_REVISION` overrides it.
    pub engine_revision: Option<String>,
    pub timeout_minutes: Option<u64>,
    pub max_parallel: Option<u64>,
    pub max_jobs: Option<u64>,
    pub cores: Option<u64>,
    /// Native runner for each system-qualified exact installable; no cross product.
    pub system_runners: BTreeMap<String, String>,
    pub kvm: bool,
    /// Exact NixOS VM test installables requiring `canix-k8s-kvm-v1` / KVM
    /// capability in addition to automatic `nixosTests.*` / `nixos-tests/*` classification.
    pub kvm_installables: Vec<String>,
    /// Exact Nix OCI image installables (`pkgs.dockerTools`) qualified via
    /// daemonless archive realization + `skopeo` digest inspection.
    pub oci_installables: Vec<String>,
    /// Optional target OCI registry prefix (e.g. `ghcr.io/caniko`) for
    /// protected-event daemonless `skopeo copy` publishing.
    pub oci_publish_registry: Option<String>,
    /// Retain exact source/installable metadata and Nix's JSON output map.
    pub capture_results: bool,
    pub artifact_retention_days: Option<u64>,
    /// Additional upload paths, e.g. receipts copied by `post_build`.
    pub artifact_paths: Vec<String>,
    pub extra_setup: Vec<String>,
    pub post_build: Vec<String>,
    /// Collect diagnostics before upload even when setup or realization failed.
    pub post_build_always: Vec<String>,
    pub extra_env: BTreeMap<String, String>,
    /// Required secrets must be explicitly bound under `extra_env`.
    pub required_secrets: Vec<String>,
    pub required_env: Vec<String>,
}

impl NixBuildConfig {
    pub(crate) fn validate_system_runners(&self, installables: &[String]) -> Result<()> {
        validate_system_runner_map(
            "simit project config: [ci.nix_build].system_runners",
            &self.system_runners,
        )?;
        if !self.system_runners.is_empty() {
            for installable in installables {
                self.installable_system(installable)?;
            }
            for members in self.groups.values() {
                self.group_system(members)?;
            }
            if !self.dependency_installables.is_empty() {
                bail!(
                    "[ci.nix_build].system_runners cannot be combined with dependency transport; native dependency producers are not supported"
                );
            }
        }
        Ok(())
    }

    pub(crate) fn validate_groups(&self, installables: &[String]) -> Result<()> {
        if self.groups.is_empty()
            && (!self.dependency_installables.is_empty()
                || !self.fresh_installables.is_empty()
                || self.dependency_max_mib.is_some())
        {
            bail!("[ci.nix_build] dependency transport and fresh_installables require groups");
        }
        for member in &self.fresh_installables {
            if !installables.contains(member) {
                bail!(
                    "[ci.nix_build].fresh_installables must select declared qualification outputs"
                );
            }
        }
        if self
            .dependency_max_mib
            .is_some_and(|mib| !(1..=8192).contains(&mib))
        {
            bail!("[ci.nix_build].dependency_max_mib must be between 1 and 8192");
        }
        if self.dependency_max_mib.is_some() && self.dependency_installables.is_empty() {
            bail!("[ci.nix_build].dependency_max_mib requires dependency_installables");
        }
        if !self.dependency_installables.is_empty() && self.check_systems.is_empty() {
            bail!("[ci.nix_build].dependency_installables requires discovered check_systems");
        }
        let mut dependencies = std::collections::BTreeSet::new();
        for member in &self.dependency_installables {
            if member.contains('^') {
                bail!(
                    "[ci.nix_build].dependency_installables does not support output selectors; dependency transport builds all outputs of unselected local derivations"
                );
            }
            if !member.starts_with(".#")
                || member.len() <= 2
                || member == ".#checks"
                || member.starts_with(".#checks.")
                || installables.contains(member)
                || !dependencies.insert(member)
            {
                bail!(
                    "[ci.nix_build].dependency_installables must be unique local build inputs, not qualification outputs"
                );
            }
        }
        if !self.dependency_installables.is_empty()
            && installables.iter().any(|member| member.contains('^'))
        {
            bail!(
                "[ci].nix_builds does not support output selectors when dependency transport is enabled; use unselected derivations"
            );
        }
        if !self.dependency_installables.is_empty()
            && installables
                .iter()
                .any(|member| !member.starts_with(".#") || member.len() <= 2)
        {
            bail!(
                "[ci].nix_builds must use source-bound local derivations when dependency transport is enabled"
            );
        }
        let mut cached = std::collections::BTreeSet::new();
        for member in &self.cache_installables {
            if !member.starts_with(".#")
                || member.len() <= 2
                || member.contains('^')
                || member == ".#checks"
                || member.starts_with(".#checks.")
                || installables.iter().any(|output| {
                    output
                        .split_once('^')
                        .map_or(output.as_str(), |(path, _)| path)
                        == member
                })
                || self.dependency_installables.contains(member)
                || !cached.insert(member)
            {
                bail!(
                    "[ci.nix_build].cache_installables must be unique local build inputs without output selectors, not qualification outputs or transported dependencies"
                );
            }
        }
        if self.engine_revision.as_deref().is_some_and(|revision| {
            revision.len() != 40
                || !revision
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }) {
            bail!("[ci.nix_build].engine_revision must be a 40-character lowercase Git revision");
        }
        if self.groups.is_empty() {
            if self.engine_revision.is_some() {
                bail!("[ci.nix_build].engine_revision requires groups");
            }
            if !self.cache_installables.is_empty() {
                bail!("[ci.nix_build].cache_installables requires groups");
            }
            if !self.check_systems.is_empty() {
                bail!("[ci.nix_build].check_systems requires groups");
            }
            return Ok(());
        }
        if !self.capture_results {
            bail!("[ci.nix_build].groups requires capture_results");
        }
        let declared = installables
            .iter()
            .collect::<std::collections::BTreeSet<_>>();
        if declared.len() != installables.len() {
            bail!("[ci.nix_build].groups cannot partition duplicate nix_builds");
        }
        let mut assigned = std::collections::BTreeSet::new();
        for (name, members) in &self.groups {
            if name.is_empty()
                || name.len() > 64
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                || members.is_empty()
            {
                bail!("[ci.nix_build].groups requires nonempty groups with identifier names");
            }
            for member in members {
                if !declared.contains(member) || !assigned.insert(member) {
                    bail!(
                        "[ci.nix_build].groups has an unknown or duplicate installable {member:?}"
                    );
                }
            }
        }
        if assigned != declared {
            bail!("[ci.nix_build].groups must assign every declared installable");
        }
        for system in &self.check_systems {
            if system.is_empty()
                || !system
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            {
                bail!("[ci.nix_build].check_systems has an invalid system");
            }
        }
        Ok(())
    }

    pub(crate) fn installable_system<'a>(&self, installable: &'a str) -> Result<&'a str> {
        let invalid = || {
            anyhow!(
                "[ci.nix_build].system_runners requires system-qualified installables such as .#checks.aarch64-linux.test: {installable}"
            )
        };
        let (_, attribute) = installable.split_once('#').ok_or_else(invalid)?;
        // Output selection is separate from the attribute path; only routing
        // uses this projection. The rendered installable retains its selector.
        let attribute = attribute
            .split_once('^')
            .map_or(attribute, |(path, _)| path);
        let mut parts = attribute.splitn(3, '.');
        let output = parts.next().ok_or_else(invalid)?;
        let system = parts.next().ok_or_else(invalid)?;
        let name = parts.next();
        let valid_output = match output {
            "checks" | "packages" | "legacyPackages" | "devShells" | "nixosTests" | "ociImages"
            | "dockerImages" => name.is_some_and(|name| !name.is_empty()),
            "formatter" | "defaultPackage" | "devShell" => name.is_none(),
            _ => false,
        };
        if !valid_output
            || !system
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(invalid());
        }
        if !self.system_runners.contains_key(system) {
            bail!("[ci.nix_build].system_runners has no native runner for {system}: {installable}");
        }
        Ok(system)
    }

    /// A shared-store job can run only members with one declared native system.
    pub(crate) fn group_system<'a>(&self, members: &'a [String]) -> Result<&'a str> {
        let first = members
            .first()
            .ok_or_else(|| anyhow!("[ci.nix_build].groups requires nonempty groups"))?;
        let system = self.installable_system(first)?;
        for member in &members[1..] {
            if self.installable_system(member)? != system {
                bail!(
                    "[ci.nix_build].groups with system_runners must be homogeneous; mixed-system groups cannot share a native runner"
                );
            }
        }
        Ok(system)
    }

    /// Generator-owned environment and retained scripts must stay runtime data.
    pub(crate) fn validate_runtime_inputs(&self, consolidation: K8sConsolidation) -> Result<()> {
        let grouped = !self.groups.is_empty() || consolidation == K8sConsolidation::Consolidated;
        for name in self.extra_env.keys() {
            if name.starts_with("SIMIT_DEPENDENCY_") || name.starts_with("SIMIT_NIX_CACHE_") {
                bail!(
                    "simit project config: [ci.nix_build].extra_env cannot override reserved generator variable {name}"
                );
            }
            if grouped
                && (name.starts_with("SIMIT_CI_")
                    || name.starts_with("SIMIT_NIX_")
                    || name == "INSTALLABLES")
            {
                bail!(
                    "simit project config: grouped [ci.nix_build].extra_env cannot override reserved runtime variable {name}"
                );
            }
        }
        if grouped {
            for (name, values) in [
                ("post_build", &self.post_build),
                ("post_build_always", &self.post_build_always),
            ] {
                if values.iter().any(|script| script.contains("${{")) {
                    bail!(
                        "simit project config: grouped [ci.nix_build].{name} cannot contain Actions expressions in retained hook scripts; bind expressions through extra_env and reference shell variables instead"
                    );
                }
            }
        }
        Ok(())
    }

    pub(crate) fn validate_push_tags(&self) -> Result<()> {
        if self.separate_events && !self.push_branches.is_empty() {
            bail!(
                "[ci.nix_build].push_branches cannot filter explicitly retained separate_events producers; migrate event evidence and policy together"
            );
        }
        validate_event_patterns("[ci.nix_build].push_branches", &self.push_branches)?;
        validate_event_patterns("[ci.nix_build].push_tags", &self.push_tags)
    }
}

fn validate_event_patterns(name: &str, patterns: &[String]) -> Result<()> {
    if patterns.iter().any(|pattern| {
        pattern.trim().is_empty()
            || pattern.chars().any(|character| {
                character.is_control()
                    || matches!(character, '\u{2028}' | '\u{2029}' | '\u{fffe}' | '\u{ffff}')
            })
    }) {
        bail!(
            "simit project config: {name} requires nonempty patterns without controls, Unicode line separators, or YAML-forbidden characters"
        );
    }
    if !patterns.is_empty() && patterns.iter().all(|pattern| pattern.starts_with('!')) {
        bail!("simit project config: {name} requires at least one positive pattern");
    }
    Ok(())
}

/// Public, credential-free CI cache configuration, independent of publication.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct NixCiCacheConfig {
    pub substituters: Vec<String>,
    pub trusted_public_keys: Vec<String>,
}

impl ProjectConfig {
    pub fn ci_cache_artifacts(&self) -> ArtifactsConfig {
        let mut artifacts = self.release.artifacts.clone();
        if let Some(cache) = &self.ci.cache {
            artifacts.substituters.clone_from(&cache.substituters);
            artifacts
                .trusted_public_keys
                .clone_from(&cache.trusted_public_keys);
        }
        artifacts
    }

    /// Crow Rust and Python CI do not qualify `[ci].nix_builds` on pull requests and the
    /// Crow prebuild only runs on default-branch pushes, so they cannot coexist there.
    /// Crow Nix-only CI builds them on every PR, so its generator skips this check.
    pub(crate) fn validate_crow_prebuild_beside(&self, provider: CiProvider) -> Result<()> {
        if provider == CiProvider::Crow
            && self
                .prebuild
                .as_ref()
                .is_some_and(PrebuildConfig::runs_on_crow)
            && !self.ci.nix_builds.is_empty()
        {
            bail!(
                "simit project config: Crow CI does not qualify [ci].nix_builds on pull requests; with [prebuild] provider = \"crow\" list them in [prebuild].nix_builds only"
            );
        }
        Ok(())
    }

    /// Whether `[ci].nix_builds` get their own matrix workflow on the primary `platform`. Without
    /// `[prebuild]` they always do; with it, the prebuild absorbs them unless the primary CI is
    /// GitHub (the only platform both share) and `[prebuild].nix_builds` or `[ci.nix_build]`
    /// configures a separate qualification matrix.
    pub fn ci_owns_nix_build_matrix(&self, platform: Platform) -> bool {
        let Some(prebuild) = &self.prebuild else {
            return true;
        };
        // The Crow prebuild only runs on default-branch pushes, so CI keeps qualifying PRs.
        prebuild.runs_on_crow()
            || (platform == Platform::Github
                && (!prebuild.nix_builds.is_empty()
                    || self.ci.nix_build != NixBuildConfig::default()))
    }
}

/// `[prebuild]` - native GitHub Nix builds shared by CI and releases.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "These fields mirror independent settings in the serialized configuration"
)]
pub struct PrebuildConfig {
    #[serde(default)]
    pub release_archives: bool,
    #[serde(default)]
    pub publish_attic: bool,
    /// rs-harbor app used for Attic publication.
    #[serde(default)]
    pub attic_app: Option<String>,
    /// GitHub-hosted runner label for each native Nix system. This keeps the
    /// prebuild additive when the project's primary CI is Forgejo or Crow.
    #[serde(default)]
    pub system_runners: BTreeMap<String, String>,
    /// Installables the prebuild realizes and publishes. Empty falls back to
    /// `[ci].nix_builds`, so a `[ci.nix_build]` matrix can qualify more outputs (checks) than
    /// the prebuild publishes.
    #[serde(default)]
    pub nix_builds: Vec<String>,
    /// Branch pushes that run the prebuild; empty preserves every branch.
    /// Pull requests still run it, and release publication uses `workflow_call`.
    #[serde(default)]
    pub push_branches: Vec<String>,
    /// `crow` renders `.crow/prebuild.yaml` for projects without a GitHub
    /// mirror: it builds and publishes on default-branch pushes only.
    #[serde(default)]
    pub provider: Option<CiProvider>,
    /// Crow only: installables (usually flake checks) qualified on pull
    /// requests and default-branch pushes, together with
    /// `nix flake check --no-build` and `nix_builds`, one secret-free
    /// `.crow/prebuild-qualify-<name>` workflow per command.
    #[serde(default)]
    pub qualify: Vec<String>,
    /// Crow qualification workflows form a dependency chain instead of running together.
    #[serde(default)]
    pub qualify_serial: bool,
    #[serde(default)]
    pub qualify_max_jobs: Option<u64>,
    #[serde(default)]
    pub qualify_cores: Option<u64>,
    #[serde(default)]
    pub qualify_timeout_minutes: Option<u64>,
    /// Emit source/lock identity, flake metadata and Nix JSON results into Crow logs.
    #[serde(default)]
    pub qualify_capture_results: bool,
    /// Freeze derivations/outputs, then realize them after the evaluator exits.
    #[serde(default)]
    pub qualify_split_evaluation: bool,
}

impl PrebuildConfig {
    pub(crate) fn validate_qualification(&self) -> Result<()> {
        if (self.qualify_serial
            || self.qualify_max_jobs.is_some()
            || self.qualify_cores.is_some()
            || self.qualify_timeout_minutes.is_some()
            || self.qualify_capture_results
            || self.qualify_split_evaluation)
            && (!self.runs_on_crow() || self.qualify.is_empty())
        {
            bail!("[prebuild].qualify_* controls require provider = \"crow\" and nonempty qualify");
        }
        if self.qualify_split_evaluation && !self.qualify_capture_results {
            bail!("[prebuild].qualify_split_evaluation requires qualify_capture_results");
        }
        for (name, value) in [
            ("qualify_max_jobs", self.qualify_max_jobs),
            ("qualify_cores", self.qualify_cores),
            ("qualify_timeout_minutes", self.qualify_timeout_minutes),
        ] {
            if value == Some(0) {
                bail!("[prebuild].{name} must be positive");
            }
        }
        Ok(())
    }

    pub(crate) fn runs_on_crow(&self) -> bool {
        self.provider == Some(CiProvider::Crow)
    }

    pub(crate) fn effective_nix_builds<'a>(&'a self, ci: &'a CiConfig) -> &'a [String] {
        // The Crow prebuild never qualifies PRs, so it must not absorb `[ci].nix_builds`.
        if self.nix_builds.is_empty() && !self.runs_on_crow() {
            &ci.nix_builds
        } else {
            &self.nix_builds
        }
    }

    pub(crate) fn effective_system_runners<'a>(
        &'a self,
        ci: &'a CiConfig,
    ) -> &'a BTreeMap<String, String> {
        if self.system_runners.is_empty() {
            &ci.nix_system_runners
        } else {
            &self.system_runners
        }
    }
}

/// `[ci.crow]` — project-side Crow workflow rendering options.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "These independent switches are part of the project TOML schema"
)]
#[serde(default, deny_unknown_fields)]
pub struct CrowCiConfig {
    pub format: CrowWorkflowFormat,
    pub image: Option<String>,
    pub nix_image: Option<String>,
    /// Project-owned orchestrator that replaces the generic Rust check steps.
    pub check_command: Option<String>,
    /// Crow secret available only to the push-event copy of `check_command`.
    /// Pull requests run the same gate without receiving this secret.
    pub check_push_secret: Option<String>,
    /// Crow secret available to `check_command` on every event, including pull
    /// requests. For read-only credentials such as a private cache pull token;
    /// excludes `check_push_secret`.
    pub check_secret: Option<String>,
    pub platform: Option<String>,
    pub labels: BTreeMap<String, String>,
    pub workspace_base: Option<String>,
    pub skip_clone: bool,
    pub combine_steps: bool,
    pub cargo_home: Option<String>,
    pub shallow_clone: bool,
    pub paths_include: Vec<String>,
    pub paths_exclude: Vec<String>,
    pub strip_ci_debug: bool,
    pub build_jobs: Option<u32>,
    pub sccache: Option<CrowSccache>,
    pub variables: BTreeMap<String, CrowVariable>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct CrowSccache {
    pub enabled: bool,
    pub env: BTreeMap<String, String>,
    pub secret: Option<String>,
}

impl CrowCiConfig {
    pub(crate) fn requires_cargo(&self) -> bool {
        self.combine_steps
            || self.shallow_clone
            || self.strip_ci_debug
            || self.build_jobs.is_some()
            || self.sccache.is_some()
    }

    pub(crate) fn validate_runtime(&self, runtime: Runtime) -> Result<()> {
        if self.requires_cargo() && runtime != Runtime::Cargo {
            bail!(
                "[ci.crow] combine_steps, shallow_clone, strip_ci_debug, build_jobs and sccache require runtime = \"cargo\""
            );
        }
        Ok(())
    }

    pub(crate) fn validate_step_runners(&self, has_step_runners: bool) -> Result<()> {
        if self.combine_steps && has_step_runners {
            bail!("[ci.crow].combine_steps cannot be combined with per-step runners");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CrowVariable {
    pub description: Option<String>,
    pub options: Vec<String>,
    pub default: Option<String>,
    pub required: bool,
}

impl Default for CrowCiConfig {
    fn default() -> Self {
        Self {
            format: CrowWorkflowFormat::Yaml,
            image: None,
            nix_image: None,
            check_command: None,
            check_push_secret: None,
            check_secret: None,
            platform: None,
            labels: BTreeMap::new(),
            workspace_base: None,
            skip_clone: false,
            combine_steps: false,
            cargo_home: None,
            shallow_clone: false,
            paths_include: Vec::new(),
            paths_exclude: Vec::new(),
            strip_ci_debug: false,
            build_jobs: None,
            sccache: None,
            variables: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CiComponent {
    FlakeWiring,
    FlakeEvaluation,
    Checks,
}

/// `[ci.pages]` — Codeberg Pages publication through a repository-local deploy app.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CodebergPagesConfig {
    /// Codeberg `<owner>/<repo>` receiving the generated `pages` branch.
    pub repo: String,
    /// Canonical hostname expected in the generated `.domains` file.
    #[serde(default)]
    pub canonical_domain: Option<String>,
    /// Nix installable that builds the generated static site.
    #[serde(default = "default_pages_site_output")]
    pub site_output: String,
    /// CI secret exposed as `CODEBERG_TOKEN` for authenticated branch pushes.
    #[serde(default = "default_codeberg_token_secret")]
    pub token_secret: String,
    /// Source branch that triggers the Pages deployment workflow.
    #[serde(default = "default_pages_source_branch")]
    pub source_branch: String,
    /// Nix app that builds and pushes the generated site.
    #[serde(default = "default_pages_deploy_app")]
    pub deploy_app: String,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseConfig {
    /// Git tag prefix; package and artifact versions remain unprefixed.
    #[serde(default)]
    pub tag_prefix: crate::release_identity::TagPrefix,
    #[serde(default)]
    pub notes: ReleaseNotesConfig,
    /// Changelog drafting performed before a release commit is created.
    #[serde(default)]
    pub changelog: ReleaseChangelogConfig,
    #[serde(default)]
    pub signing: ReleaseSigningConfig,
    #[serde(default)]
    pub publish: ReleasePublishConfig,
    #[serde(default)]
    pub smoke: ReleaseSmokeConfig,
    /// Codeberg/Forgejo release publication via the REST API.
    #[serde(default)]
    pub codeberg: Option<CodebergReleaseConfig>,
    /// GitHub release publication via the GitHub REST API.
    #[serde(default)]
    pub github: Option<GithubReleaseConfig>,
    /// Build matrix + signing knobs for the comprehensive release workflow.
    #[serde(default)]
    pub artifacts: ArtifactsConfig,
    /// Optional Attic (Nix binary cache) push.
    #[serde(default)]
    pub attic: Option<AtticConfig>,
    /// Optional Mastodon/Matrix stable-release announcements.
    #[serde(default)]
    pub announce: Option<AnnounceConfig>,
    /// Optional Windows Authenticode signing of release `.exe`s.
    #[serde(default)]
    pub windows_signing: Option<WindowsSigningConfig>,
    /// Optional upload of the prebuilt `release/*.whl` to `PyPI`.
    #[serde(default)]
    pub pypi: Option<PypiReleaseConfig>,
}

/// `[release.pypi]` — upload the wheels the release build left in `release/`
/// (e.g. from a Nix release bundle) to `PyPI` with `uv publish`. Unlike
/// `[ci].pypi_*`, nothing is built here: the wheels are release artifacts.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PypiReleaseConfig {
    /// Authenticate with `PyPI` trusted publishing (GitHub OIDC). Register the
    /// trusted publisher with workflow `release.yml`.
    #[serde(default)]
    pub trusted_publishing: bool,
    /// API-token secret used when `trusted_publishing` is off.
    #[serde(default = "default_pypi_release_token_secret")]
    pub token_secret: String,
}

fn default_pypi_release_token_secret() -> String {
    "PYPI_TOKEN".to_owned()
}

/// `[release.changelog]` — optional Codex-assisted Keep a Changelog drafting.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseChangelogConfig {
    /// Draft `[Unreleased]` from commits before `simit release` promotes it.
    #[serde(default)]
    pub auto_draft: bool,
}

/// Explicit notes policy overrides the legacy hosted `body_from_changelog` flag.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseNotesConfig {
    pub source: Option<ReleaseNotesSource>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ReleaseNotesSource {
    Changelog,
    Git,
    None,
}

impl ReleaseConfig {
    pub fn notes_source(&self, platform: Platform) -> ReleaseNotesSource {
        self.notes.source.unwrap_or_else(|| {
            let body_from_changelog = match platform {
                Platform::Github => self.github.as_ref().map(|r| r.body_from_changelog),
                Platform::Forgejo => self.codeberg.as_ref().map(|r| r.body_from_changelog),
                Platform::Gitlab => None,
            };
            if body_from_changelog == Some(false) {
                ReleaseNotesSource::None
            } else {
                ReleaseNotesSource::Changelog
            }
        })
    }
}

/// `[release.publish]` — downstream publisher failure policy.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleasePublishConfig {
    /// How generated CI decides whether downstream publishers are hard-required.
    #[serde(default)]
    pub enforcement: ReleasePublisherEnforcement,
    /// Per-channel lifecycle overrides. Explicit entries take precedence over
    /// the legacy global enforcement setting.
    #[serde(default)]
    pub channels: BTreeMap<String, ReleasePublisherPolicy>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ReleasePublisherPolicy {
    Disabled,
    Staged,
    Required,
}

impl ReleasePublishConfig {
    pub fn policy(&self, channel: &str) -> Option<ReleasePublisherPolicy> {
        self.channels.get(channel).copied()
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ReleasePublisherEnforcement {
    /// Preserve the historical behavior: credentials marked required by the
    /// generated contract fail preflight; optional publishers may skip.
    #[default]
    Declared,
    /// Probe public package destinations. Missing credentials/artifacts are
    /// soft until the channel has evidence of a previous successful publish,
    /// then become hard failures.
    ActivatedRemote,
}

/// `[release.announce]` — post a stable-release note to Mastodon and/or Matrix.
/// Presence enables the step; each backend is skipped when its secrets are unset.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AnnounceConfig {
    #[serde(default = "default_mastodon_token_secret")]
    pub mastodon_token_secret: String,
    #[serde(default = "default_mastodon_base_url_secret")]
    pub mastodon_base_url_secret: String,
    #[serde(default = "default_matrix_token_secret")]
    pub matrix_token_secret: String,
    #[serde(default = "default_matrix_homeserver_secret")]
    pub matrix_homeserver_secret: String,
    #[serde(default = "default_matrix_room_secret")]
    pub matrix_room_secret: String,
}

fn default_mastodon_token_secret() -> String {
    "MASTODON_TOKEN".to_owned()
}
fn default_mastodon_base_url_secret() -> String {
    "MASTODON_BASE_URL".to_owned()
}
fn default_matrix_token_secret() -> String {
    "MATRIX_TOKEN".to_owned()
}
fn default_matrix_homeserver_secret() -> String {
    "MATRIX_HOMESERVER".to_owned()
}
fn default_matrix_room_secret() -> String {
    "MATRIX_ROOM".to_owned()
}

/// How `[release.windows_signing]` produces Authenticode signatures.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum WindowsSigningProvider {
    /// Sign loose `.exe`s with osslsigncode and a PFX secret, then package them.
    #[default]
    Osslsigncode,
    /// Submit finished release archives to `SignPath` (GitHub Actions only).
    Signpath,
}

/// `[release.windows_signing]` — Authenticode-sign Windows `.exe`s.
///
/// `provider = "osslsigncode"` (default) uses `dir`, `binaries`, `sign_*`,
/// `timestamp_url`, the archive names and the PFX secrets. `provider =
/// "signpath"` uses the `SignPath` fields instead; mixing is rejected by
/// [`Self::validate`].
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WindowsSigningConfig {
    #[serde(default)]
    pub provider: WindowsSigningProvider,
    /// osslsigncode: directory holding the built `.exe`s, relative to the workspace.
    pub dir: Option<String>,
    /// osslsigncode: binary basenames (without `.exe`).
    #[serde(default)]
    pub binaries: Vec<String>,
    /// osslsigncode: `-n` program name.
    pub sign_name: Option<String>,
    /// osslsigncode: `-i` info URL.
    pub sign_url: Option<String>,
    /// osslsigncode: RFC3161 timestamp URL.
    pub timestamp_url: Option<String>,
    /// osslsigncode: tar.gz archive name with `{version}` placeholder.
    pub tar_archive: Option<String>,
    /// osslsigncode: zip archive name with `{version}` placeholder.
    pub zip_archive: Option<String>,
    pub pfx_secret: Option<String>,
    pub pass_secret: Option<String>,
    pub subject_secret: Option<String>,
    /// `SignPath`: organization ID.
    pub organization_id: Option<String>,
    /// `SignPath`: project slug.
    pub project_slug: Option<String>,
    /// `SignPath`: signing policy slug, e.g. `release-signing`.
    pub signing_policy_slug: Option<String>,
    /// `SignPath`: artifact configuration slug; the project default when unset.
    pub artifact_configuration_slug: Option<String>,
    /// `SignPath`: Actions secret holding the API token (default `SIGNPATH_API_TOKEN`).
    pub api_token_secret: Option<String>,
    /// `SignPath`: release archives (`.zip`, `{version}` allowed) to submit.
    #[serde(default)]
    pub archives: Vec<String>,
    /// `SignPath`: PE files inside each archive that must end up signed.
    #[serde(default)]
    pub pe_files: Vec<String>,
    /// `SignPath`: seconds to wait per request, including manual approval
    /// (default 3600, at most 21600).
    pub wait_timeout_seconds: Option<u32>,
}

impl WindowsSigningConfig {
    pub fn dir(&self) -> &str {
        self.dir.as_deref().unwrap_or("release/windows-x86_64")
    }
    pub fn timestamp_url(&self) -> &str {
        self.timestamp_url
            .as_deref()
            .unwrap_or("http://timestamp.digicert.com")
    }
    pub fn pfx_secret(&self) -> &str {
        self.pfx_secret.as_deref().unwrap_or("WINDOWS_SIGNING_PFX")
    }
    pub fn pass_secret(&self) -> &str {
        self.pass_secret
            .as_deref()
            .unwrap_or("WINDOWS_SIGNING_PASS")
    }
    pub fn subject_secret(&self) -> &str {
        self.subject_secret
            .as_deref()
            .unwrap_or("WINDOWS_SIGNING_SUBJECT")
    }
    pub fn api_token_secret(&self) -> &str {
        self.api_token_secret
            .as_deref()
            .unwrap_or("SIGNPATH_API_TOKEN")
    }
    pub fn wait_timeout_seconds(&self) -> u32 {
        self.wait_timeout_seconds.unwrap_or(3600)
    }
    pub fn is_signpath(&self) -> bool {
        self.provider == WindowsSigningProvider::Signpath
    }

    /// Check that exactly the fields of the selected provider are set.
    pub fn validate(&self) -> Result<()> {
        const P: &str = "simit project config: [release.windows_signing]";
        let ossl_set = [
            ("dir", self.dir.is_some()),
            ("binaries", !self.binaries.is_empty()),
            ("sign_name", self.sign_name.is_some()),
            ("sign_url", self.sign_url.is_some()),
            ("timestamp_url", self.timestamp_url.is_some()),
            ("tar_archive", self.tar_archive.is_some()),
            ("zip_archive", self.zip_archive.is_some()),
            ("pfx_secret", self.pfx_secret.is_some()),
            ("pass_secret", self.pass_secret.is_some()),
            ("subject_secret", self.subject_secret.is_some()),
        ];
        let signpath_set = [
            ("organization_id", self.organization_id.is_some()),
            ("project_slug", self.project_slug.is_some()),
            ("signing_policy_slug", self.signing_policy_slug.is_some()),
            (
                "artifact_configuration_slug",
                self.artifact_configuration_slug.is_some(),
            ),
            ("api_token_secret", self.api_token_secret.is_some()),
            ("archives", !self.archives.is_empty()),
            ("pe_files", !self.pe_files.is_empty()),
            ("wait_timeout_seconds", self.wait_timeout_seconds.is_some()),
        ];
        let (foreign, provider, other) = if self.is_signpath() {
            (&ossl_set[..], "signpath", "osslsigncode")
        } else {
            (&signpath_set[..], "osslsigncode", "signpath")
        };
        if let Some((name, _)) = foreign.iter().find(|(_, set)| *set) {
            bail!(
                "{P}.{name} belongs to provider = \"{other}\" and cannot be used with provider = \"{provider}\""
            );
        }
        if !self.is_signpath() {
            for (name, value) in [
                ("sign_name", &self.sign_name),
                ("sign_url", &self.sign_url),
                ("tar_archive", &self.tar_archive),
                ("zip_archive", &self.zip_archive),
            ] {
                if value.as_deref().is_none_or(|v| v.trim().is_empty()) {
                    bail!("{P}.{name} is required for provider = \"osslsigncode\"");
                }
            }
            if self.binaries.is_empty() {
                bail!("{P}.binaries is required for provider = \"osslsigncode\"");
            }
            return Ok(());
        }
        let ident = |name: &str, value: &Option<String>, required: bool| -> Result<()> {
            match value {
                None if required => bail!("{P}.{name} is required for provider = \"signpath\""),
                Some(v)
                    if v.is_empty()
                        || !v
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) =>
                {
                    bail!(
                        "{P}.{name} {v:?} must be non-empty ASCII letters, digits, '-', '_' or '.'"
                    )
                }
                _ => Ok(()),
            }
        };
        ident("organization_id", &self.organization_id, true)?;
        ident("project_slug", &self.project_slug, true)?;
        ident("signing_policy_slug", &self.signing_policy_slug, true)?;
        ident(
            "artifact_configuration_slug",
            &self.artifact_configuration_slug,
            false,
        )?;
        if let Some(secret) = &self.api_token_secret {
            validate_github_actions_secret_identifier(&format!("{P}.api_token_secret"), secret)?;
        }
        if self.archives.is_empty() || self.pe_files.is_empty() {
            bail!(
                "{P}.archives and .pe_files must each list at least one entry for provider = \"signpath\""
            );
        }
        for archive in &self.archives {
            validate_extract_text("[release.windows_signing].archives", archive)?;
            if archive.contains('/') || archive.rsplit_once('.').is_none_or(|(_, ext)| ext != "zip")
            {
                bail!("{P}.archives {archive:?} must be a bare file name ending in .zip");
            }
        }
        for pe in &self.pe_files {
            validate_extract_text("[release.windows_signing].pe_files", pe)?;
            if pe.starts_with('/') || pe.split('/').any(|part| part == "..") || pe.contains('{') {
                bail!(
                    "{P}.pe_files {pe:?} must be a relative path inside the archive without `..` or placeholders"
                );
            }
        }
        if !(60..=21600).contains(&self.wait_timeout_seconds()) {
            bail!("{P}.wait_timeout_seconds must be between 60 and 21600");
        }
        Ok(())
    }
}

/// `[release.artifacts]` — release workflow build + signing configuration.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ArtifactsConfig {
    /// Opt into the conventional rs-harbor `release-bundle` output.
    ///
    /// This is deliberately a small project-facing switch. A nonempty
    /// `platforms` list selects the same default, and projects may keep an
    /// explicit `nix_bundle_attrs` list when they publish more than one
    /// bundle; the explicit list wins in that case.
    #[serde(default)]
    pub prebuild_binaries: bool,
    /// Require `[package.metadata.binstall]` to match the release bundle, so
    /// `cargo binstall <crate>` finds the published archives. Checked by
    /// `simit release verify` and synced by `simit binstall sync`.
    #[serde(default)]
    pub binstall: bool,
    /// Operating systems the release must ship binaries for. Each entry
    /// expands to the native Nix system and runner that builds its archives,
    /// so a project does not repeat the system-to-runner table. Entries in
    /// `system_runners` win over the expanded default for the same system.
    #[serde(default)]
    pub platforms: Vec<ReleasePlatform>,
    /// Native Nix system to GitHub-hosted runner label. When set, the release
    /// workflow builds `packages.<system>.<bundle>` in one matrix job per
    /// system and merges the archives into the single signed release.
    #[serde(default)]
    pub system_runners: BTreeMap<String, String>,
    /// Runner label for the release job; defaults to the CI runner or `atlas`.
    pub runner: Option<String>,
    /// `nix.conf` substituters added in the install-nix step.
    #[serde(default)]
    pub substituters: Vec<String>,
    /// `nix.conf` trusted-public-keys added in the install-nix step.
    #[serde(default)]
    pub trusted_public_keys: Vec<String>,
    /// GitHub Actions secret holding netrc content for private substituters.
    pub netrc_secret: Option<String>,
    /// Flake attribute whose `.version` must equal the tag
    /// (`nix eval --raw .#<attr>.version`). Skipped when unset.
    pub version_attr: Option<String>,
    /// Optional supply-chain gate command run before building.
    pub supply_chain_command: Option<String>,
    /// Build-step body lines, emitted verbatim (project-specific).
    #[serde(default)]
    pub build_commands: Vec<String>,
    /// Explicit Nix output attributes that produce flat release bundles.
    ///
    /// Each bundle must contain regular top-level release files and exactly
    /// one `*-release-manifest.json` whose version matches the release tag.
    /// Project-specific `build_commands` remain additive for formats that
    /// cannot be represented by the generic bundle contract.
    #[serde(default)]
    pub nix_bundle_attrs: Vec<String>,
    /// Build and package binaries directly on native Actions runners.
    #[serde(default)]
    pub cargo: Vec<CargoReleaseArtifact>,
    /// Override Nix setup for required release gates. A flake version check
    /// always needs Nix, regardless of this setting.
    pub validation_nix: Option<bool>,
    /// SBOM / supply-chain report command lines, emitted verbatim before the
    /// build step when non-empty.
    #[serde(default)]
    pub sbom_commands: Vec<String>,
    /// `sha256sum` arguments (globs relative to `release/`) for SHA256SUMS.txt.
    #[serde(default)]
    pub checksum_globs: Vec<String>,
    /// Committed minisign public key used to verify the signed checksums.
    #[serde(default = "default_minisign_pub")]
    pub minisign_pub: String,
    /// Skip artifact signing (minisign + cosign) when false.
    #[serde(default = "default_true")]
    pub sign: bool,
    /// Archive members promoted to standalone release assets before the
    /// checksums are generated, so they are hashed, signed, attested and
    /// uploaded like every other asset.
    #[serde(default)]
    pub extract: Vec<ExtractAssetConfig>,
}

/// `[[release.artifacts.cargo]]` — one native runner job and one archive.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CargoReleaseArtifact {
    pub id: String,
    pub runner: String,
    pub target: String,
    pub toolchain: String,
    #[serde(default)]
    pub packages: Vec<String>,
    pub binaries: Vec<String>,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default = "default_true")]
    pub default_features: bool,
    pub archive: String,
    pub prefix: Option<String>,
    pub setup: Option<String>,
}

impl CargoReleaseArtifact {
    pub fn linux(&self) -> bool {
        self.target.ends_with("-linux-gnu")
    }

    pub fn windows(&self) -> bool {
        self.target.ends_with("-pc-windows-msvc") || self.target.ends_with("-pc-windows-gnu")
    }
}

/// `[release.artifacts].platforms` — an operating system whose archives the
/// release must ship. Each platform names the native Nix system and runner
/// that produce it, so projects do not repeat that table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReleasePlatform {
    Linux,
    Macos,
    Windows,
}

impl ReleasePlatform {
    pub const fn key(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Macos => "macos",
            Self::Windows => "windows",
        }
    }

    /// The Nix system and GitHub-hosted runner that build this platform's
    /// archives. Windows archives are cross-built by the Linux job's
    /// `x86_64-pc-windows-gnu` target, so they need no runner of their own.
    pub const fn native_runner(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Linux => Some(("x86_64-linux", "ubuntu-24.04")),
            Self::Macos => Some(("aarch64-darwin", "macos-15")),
            Self::Windows => None,
        }
    }

    /// Whether an evaluated binstall archive target triple serves this
    /// platform.
    pub fn serves_target(self, target: &str) -> bool {
        match self {
            Self::Linux => target.contains("-unknown-linux-"),
            Self::Macos => target.ends_with("-apple-darwin"),
            Self::Windows => target.contains("-pc-windows-"),
        }
    }
}

/// `[[release.artifacts.extract]]` — copy one archive member into `release/`
/// as its own asset. `{version}` is the only placeholder.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExtractAssetConfig {
    /// Archive in `release/` (`.zip`, `.tar.gz` or `.tgz`).
    pub archive: String,
    /// Path of the member inside the archive.
    pub member: String,
    /// New top-level file name in `release/`.
    pub asset: String,
}

impl ExtractAssetConfig {
    /// `value` for a double-quoted shell word run after `. ./release-env`.
    pub fn shell_word(value: &str) -> String {
        value.replace("{version}", "${VERSION}")
    }
}

/// Reject anything that could be reinterpreted by the shell, a glob or a
/// placeholder expander; `{version}` is stripped first.
fn validate_extract_text(what: &str, value: &str) -> Result<()> {
    let rest = value.replace("{version}", "");
    if value.is_empty()
        || rest
            .chars()
            .any(|c| c.is_control() || "\"$`\\{}*?[]".contains(c))
    {
        bail!(
            "simit project config: [[release.artifacts.extract]] {what} {value:?} must be non-empty, contain no quotes, $, backslash, glob characters or control characters, and use only the {{version}} placeholder"
        );
    }
    Ok(())
}

impl ArtifactsConfig {
    fn validate_cargo(&self) -> Result<()> {
        const FIELD: &str = "[[release.artifacts.cargo]]";
        let mut ids = std::collections::BTreeSet::new();
        let mut archives = std::collections::BTreeSet::new();
        let identifier = |value: &str| {
            value.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        };
        let file_component = |value: &str| {
            let example = value.replace("{version}", "0.0.0");
            example.starts_with(|c: char| c.is_ascii_alphanumeric())
                && !example.ends_with('.')
                && example
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        for job in &self.cargo {
            let label = format!("{FIELD} {:?}", job.id);
            if !identifier(&job.id) || !ids.insert(job.id.to_ascii_lowercase()) {
                bail!("{label}: id must be a unique alphanumeric, '_' or '-' identifier");
            }
            validate_runner_label(&job.runner)
                .map_err(|error| anyhow!("{label}: runner: {error}"))?;
            if !identifier(&job.target)
                || !(job.linux() || job.windows() || job.target.ends_with("-apple-darwin"))
            {
                bail!(
                    "{label}: target must be a native Linux GNU, macOS, or Windows Rust host triple"
                );
            }
            if !semver::Version::parse(&job.toolchain)
                .is_ok_and(|v| v.pre.is_empty() && v.build.is_empty())
                && !job.toolchain.strip_prefix("nightly-").is_some_and(|date| {
                    chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
                        .is_ok_and(|d| d.format("%Y-%m-%d").to_string() == date)
                })
            {
                bail!("{label}: toolchain must be an exact Rust version or a dated nightly");
            }
            let mut binaries = std::collections::BTreeSet::new();
            if job.binaries.is_empty()
                || !job
                    .binaries
                    .iter()
                    .all(|bin| identifier(bin) && binaries.insert(bin.to_ascii_lowercase()))
            {
                bail!("{label}: binaries must list unique Cargo binary names");
            }
            if !job.packages.iter().all(|package| identifier(package)) {
                bail!("{label}: packages must list Cargo package names");
            }
            if !job.features.iter().all(|feature| {
                !feature.is_empty()
                    && feature
                        .chars()
                        .all(|c| c.is_alphanumeric() || "-_.:+/?".contains(c))
            }) {
                bail!("{label}: features must list individual Cargo feature names");
            }
            if !file_component(&job.archive)
                || !(job.archive.ends_with(".tar.gz")
                    || job
                        .archive
                        .rsplit_once('.')
                        .is_some_and(|(_, ext)| ext == "zip"))
                || !archives.insert(job.archive.to_ascii_lowercase())
            {
                bail!(
                    "{label}: archive must be a unique bare .tar.gz or .zip filename (only {{version}} is supported)"
                );
            }
            if job
                .prefix
                .as_deref()
                .is_some_and(|prefix| !file_component(prefix))
            {
                bail!(
                    "{label}: prefix must be a bare directory name (only {{version}} is supported)"
                );
            }
        }
        Ok(())
    }

    /// Validate `[[release.artifacts.extract]]` entries.
    pub fn validate_extract(&self) -> Result<()> {
        let bare = |what: &str, value: &str| -> Result<()> {
            validate_extract_text(what, value)?;
            if value.contains('/') || value == "." || value == ".." {
                bail!(
                    "simit project config: [[release.artifacts.extract]] {what} {value:?} must be a bare file name"
                );
            }
            Ok(())
        };
        let mut assets = std::collections::BTreeSet::new();
        for entry in &self.extract {
            bare("archive", &entry.archive)?;
            bare("asset", &entry.asset)?;
            validate_extract_text("member", &entry.member)?;
            if entry.member.starts_with('/') || entry.member.split('/').any(|part| part == "..") {
                bail!(
                    "simit project config: [[release.artifacts.extract]] member {:?} must be a relative path without `..`",
                    entry.member
                );
            }
            if ![".zip", ".tar.gz", ".tgz"]
                .iter()
                .any(|ext| entry.archive.ends_with(ext))
            {
                bail!(
                    "simit project config: [[release.artifacts.extract]] archive {:?} must end in .zip, .tar.gz or .tgz",
                    entry.archive
                );
            }
            if entry.asset.starts_with("SHA256SUMS.txt")
                || entry.asset.ends_with(".cosign.bundle")
                || entry.asset.ends_with(".intoto.bundle")
            {
                bail!(
                    "simit project config: [[release.artifacts.extract]] asset {:?} collides with generated integrity files",
                    entry.asset
                );
            }
            if !assets.insert(entry.asset.as_str()) {
                bail!(
                    "simit project config: [[release.artifacts.extract]] asset {:?} is listed twice",
                    entry.asset
                );
            }
        }
        if let Some(entry) = self.extract.iter().find(|entry| {
            self.extract
                .iter()
                .any(|other| other.archive == entry.asset)
        }) {
            bail!(
                "simit project config: [[release.artifacts.extract]] asset {:?} equals an archive name",
                entry.asset
            );
        }
        Ok(())
    }
}

impl ArtifactsConfig {
    /// Resolve the Nix outputs that the release workflow must build.
    pub fn effective_nix_bundle_attrs(&self) -> Vec<String> {
        if !self.nix_bundle_attrs.is_empty() {
            self.nix_bundle_attrs.clone()
        } else if self.prebuild_binaries || !self.platforms.is_empty() {
            // A platform list names archives, so it also names the bundle that
            // produces them; requiring `prebuild_binaries` as well only made
            // every desktop config restate the same opt-in twice.
            vec!["release-bundle".to_owned()]
        } else {
            Vec::new()
        }
    }

    /// The runner matrix the release workflow builds: `platforms` defaults
    /// with explicit `system_runners` entries winning for the same system.
    pub fn effective_system_runners(&self) -> BTreeMap<String, String> {
        let mut runners: BTreeMap<String, String> = self
            .platforms
            .iter()
            .filter_map(|platform| platform.native_runner())
            .map(|(system, runner)| (system.to_owned(), runner.to_owned()))
            .collect();
        runners.extend(self.system_runners.clone());
        runners
    }

    /// Validate the per-system bundle matrix and the binstall opt-in.
    pub fn validate_release_bundles(&self) -> Result<()> {
        const P: &str = "simit project config: [release.artifacts].system_runners";
        const SYSTEMS: [&str; 4] = [
            "x86_64-linux",
            "aarch64-linux",
            "aarch64-darwin",
            "x86_64-darwin",
        ];
        if !self.system_runners.is_empty() {
            validate_system_runner_map(P, &self.system_runners)?;
            if let Some(system) = self
                .system_runners
                .keys()
                .find(|system| !SYSTEMS.contains(&system.as_str()))
            {
                bail!(
                    "{P} has unsupported Nix system `{system}`; use one of {}",
                    SYSTEMS.join(", ")
                );
            }
        }
        if self.platforms.contains(&ReleasePlatform::Windows)
            && !self.platforms.contains(&ReleasePlatform::Linux)
        {
            bail!(
                "simit project config: [release.artifacts].platforms lists `windows` without `linux`; the x86_64-linux job cross-builds the Windows archives"
            );
        }
        if (self.binstall || !self.system_runners.is_empty())
            && self.effective_nix_bundle_attrs().is_empty()
        {
            bail!(
                "simit project config: [release.artifacts].binstall and system_runners require prebuild_binaries or nix_bundle_attrs"
            );
        }
        Ok(())
    }
}

fn default_minisign_pub() -> String {
    "keys/minisign.pub".to_owned()
}

/// `[release.attic]` — push built Nix closures to an Attic cache.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AtticConfig {
    /// Cache name, e.g. `canix`.
    pub cache: String,
    /// Attic server URL.
    pub url: String,
    /// Env var holding the directory of per-project token files.
    #[serde(default = "default_attic_token_dir_env")]
    pub token_dir_env: String,
    /// Token file name within `$<token_dir_env>`.
    pub token_name: String,
    /// Optional Actions secret used by GitHub-hosted prebuild jobs.
    #[serde(default)]
    pub token_secret: Option<String>,
    /// `--out-link` result paths pushed to the cache.
    #[serde(default)]
    pub result_links: Vec<String>,
}

fn default_attic_token_dir_env() -> String {
    "ATTIC_TOKENS_DIR".to_owned()
}

/// `[release.codeberg]` — create the Codeberg/Forgejo release and upload assets.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CodebergReleaseConfig {
    /// `<owner>/<repo>` whose release receives the uploaded assets.
    pub repo: String,
    /// REST API base URL.
    #[serde(default = "default_codeberg_api_base")]
    pub api_base: String,
    /// CI secret holding the API token.
    #[serde(default = "default_codeberg_token_secret")]
    pub token_secret: String,
    /// `target_commitish` the release tag points at.
    #[serde(default = "default_release_target_branch")]
    pub target_branch: String,
    /// Use `CHANGELOG.md` as the release body.
    #[serde(default = "default_true")]
    pub body_from_changelog: bool,
}

/// `[release.github]` — create a GitHub release and upload assets.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GithubReleaseConfig {
    /// `<owner>/<repo>` whose release receives the uploaded assets.
    pub repo: String,
    /// REST API base URL.
    #[serde(default = "default_github_api_base")]
    pub api_base: String,
    /// CI secret holding the API token. Defaults to GitHub's built-in token.
    #[serde(default = "default_github_token_secret")]
    pub token_secret: String,
    /// `target_commitish` the release tag points at.
    #[serde(default = "default_release_target_branch")]
    pub target_branch: String,
    /// Use `CHANGELOG.md` as the release body.
    #[serde(default = "default_true")]
    pub body_from_changelog: bool,
}

fn default_release_target_branch() -> String {
    "main".to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCodebergRelease {
    pub repo: String,
    pub api_base: String,
    pub token_secret: String,
    pub target_branch: String,
    pub body_from_changelog: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseProvider {
    Forgejo,
    Github,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedReleaseTarget {
    pub provider: ReleaseProvider,
    pub repo: String,
    pub api_base: String,
    pub token_secret: String,
    pub target_branch: String,
    pub body_from_changelog: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCodebergPages {
    pub repo: String,
    pub owner: String,
    pub canonical_domain: Option<String>,
    pub site_output: String,
    pub token_secret: String,
    pub source_branch: String,
    pub deploy_app: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedVscode {
    pub extension_dir: String,
    pub runner: Option<String>,
    pub codeberg_repo: Option<String>,
    pub codeberg_owner: Option<String>,
    pub codeberg_api_base: String,
    pub codeberg_token_secret: String,
    pub pat_source: VscodePatSource,
    pub vsce_pat_file_env: String,
    pub ovsx_pat_file_env: String,
    pub vsce_pat_secret: String,
    pub ovsx_pat_secret: String,
    pub environment: String,
    pub package_command: String,
    pub cargo_package: Option<String>,
    pub prepublish_commands: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedJetbrains {
    pub plugin_dir: String,
    pub plugin_xml_id: String,
    pub package_installable: String,
    pub runner: Option<String>,
    pub cargo_package: Option<String>,
    pub channel: Option<String>,
    pub credential_source: JetbrainsCredentialSource,
    pub environment: String,
    pub marketplace_token_file_env: String,
    pub certificate_chain_file_env: String,
    pub private_key_file_env: String,
    pub private_key_password_file_env: String,
    pub marketplace_token_secret: String,
    pub certificate_chain_secret: String,
    pub private_key_secret: String,
    pub private_key_password_secret: String,
    pub prepublish_commands: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseSigningConfig {
    /// `OpenPGP` fingerprint used to sign and verify release tags.
    pub key: Option<String>,

    /// Public keyring committed for CI-side `git verify-tag`.
    #[serde(default = "default_release_trust_root")]
    pub trust_root: String,

    /// Whether release publishing must have a usable signing trust root.
    #[serde(default = "default_true")]
    pub required: bool,
}

impl Default for ReleaseSigningConfig {
    fn default() -> Self {
        Self {
            key: None,
            trust_root: default_release_trust_root(),
            required: true,
        }
    }
}

fn default_release_trust_root() -> String {
    "keys/maintainers.gpg".to_owned()
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseSmokeConfig {
    /// Command run after artifact signing/provenance and before publishing.
    pub command: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HomebrewConfig {
    /// Formula name; if omitted, derived from Cargo package name.
    pub name: Option<String>,

    /// Binaries to install. If omitted, defaults to `[name]`.
    #[serde(default)]
    pub binaries: Vec<String>,

    /// Tap repo URL. Required when `[homebrew]` is present.
    pub tap_url: String,

    /// Actions secret sourced into `HOMEBREW_TAP_TOKEN`.
    #[serde(default = "default_homebrew_tap_token_secret")]
    pub tap_token_secret: String,

    /// Description for the formula. If omitted, derived from Cargo metadata.
    pub description: Option<String>,

    /// Homepage URL. If omitted, derived from Cargo metadata.
    pub homepage: Option<String>,

    /// SPDX license identifier. If omitted, derived from Cargo metadata.
    pub license: Option<String>,

    /// Codeberg/GitHub `<owner>/<repo>` for release downloads.
    pub download_repo: String,

    /// Archive filename pattern with `{name}`, `{version}`, `{arch}`, `{os}`.
    #[serde(default = "default_archive_pattern")]
    pub archive_pattern: String,

    /// Per-platform enable flags. Each defaults to true.
    #[serde(default)]
    pub platforms: HomebrewPlatformsConfig,
}

fn default_archive_pattern() -> String {
    "{name}-{version}-{arch}-{os}.tar.gz".to_owned()
}

fn default_homebrew_tap_token_secret() -> String {
    "homebrew_tap_token".to_owned()
}

fn default_windows_archive_pattern() -> String {
    "{name}-{version}-{arch}-windows.zip".to_owned()
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "These fields mirror independent settings in the serialized configuration"
)]
pub struct HomebrewPlatformsConfig {
    #[serde(default = "default_true")]
    pub darwin_arm: bool,
    #[serde(default)]
    pub darwin_intel: bool,
    #[serde(default = "default_true")]
    pub linux_arm: bool,
    #[serde(default = "default_true")]
    pub linux_intel: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ChocolateyConfig {
    /// Chocolatey package display name; if omitted, derived from Cargo package name.
    pub name: Option<String>,

    /// Nuspec package identifier; if omitted, derived from the resolved name.
    pub id: Option<String>,

    /// Nuspec title; if omitted, derived from the resolved name.
    pub title: Option<String>,

    /// Nuspec authors. If omitted, derived from Cargo package authors when available.
    pub authors: Option<String>,

    /// Nuspec description. If omitted, derived from Cargo metadata.
    pub description: Option<String>,

    /// Nuspec summary.
    pub summary: Option<String>,

    /// Project URL. If omitted, derived from Cargo package homepage.
    pub project_url: Option<String>,

    /// License URL.
    pub license_url: Option<String>,

    /// Package icon URL.
    pub icon_url: Option<String>,

    /// URL for the package source.
    pub package_source_url: Option<String>,

    /// Documentation URL.
    pub docs_url: Option<String>,

    /// Bug tracker URL.
    pub bug_tracker_url: Option<String>,

    /// Project source URL.
    pub project_source_url: Option<String>,

    /// Space-separated Chocolatey tags.
    pub tags: Option<String>,

    /// Release notes URL.
    pub release_notes_url: Option<String>,

    /// Codeberg/GitHub `<owner>/<repo>` for release downloads.
    pub download_repo: String,

    /// Archive filename pattern with `{name}`, `{version}`, `{arch}`.
    #[serde(default = "default_windows_archive_pattern")]
    pub archive_pattern: String,

    /// Chocolatey push settings.
    #[serde(default)]
    pub push: ChocolateyPushConfig,

    /// `nix shell` packages providing `choco` (and `simit`) for the generated
    /// release step. Lets a project point at a fork that already ships the
    /// chocolatey package — e.g.
    /// `github:caniko/nixpkgs/add-chocolatey-scoop#chocolatey github:caniko/simit`
    /// — until it lands in upstream nixpkgs. Defaults to `nixpkgs#chocolatey`.
    #[serde(default = "default_chocolatey_nix_tool")]
    pub nix_tool: String,

    /// Env var the publish step reads the push API key from (passed to
    /// `--api-key-env`). Defaults to `CHOCOLATEY_API_KEY`.
    #[serde(default = "default_chocolatey_api_key_env")]
    pub api_key_env: String,

    /// Actions secret sourced into `api_key_env`. Defaults to
    /// `chocolatey_api_key`. Ignored when `api_key_from_runner` is true.
    #[serde(default = "default_chocolatey_api_key_secret")]
    pub api_key_secret: String,

    /// When true, do not source the key from an Actions secret — assume the
    /// forge runner already provides `api_key_env` in the job environment (e.g.
    /// a Forgejo runner credential exposed as a container env var).
    #[serde(default)]
    pub api_key_from_runner: bool,

    /// Chocolatey packages this package depends on (nuspec `<dependencies>`).
    #[serde(default)]
    pub dependencies: Vec<ChocolateyDependency>,

    /// Start menu shortcuts created after the unzip and removed on uninstall.
    #[serde(default)]
    pub shortcuts: Vec<ChocolateyShortcut>,

    /// Executables inside the zip that get a GUI shim (an empty `<exe>.gui`
    /// marker), so launching them from a shell does not wait for the window.
    #[serde(default)]
    pub gui_exes: Vec<String>,
}

/// One Start menu shortcut in `chocolateyInstall.ps1`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ChocolateyShortcut {
    /// Shortcut name, without `.lnk` or any path separator.
    pub name: String,
    /// Path of the target inside the zip, relative to the tools directory.
    pub target: String,
    #[serde(default)]
    pub arguments: Option<String>,
    /// Icon path inside the zip, optionally followed by `,<index>`.
    #[serde(default)]
    pub icon: Option<String>,
}

/// One nuspec `<dependency>`: package id and optional version (range).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ChocolateyDependency {
    pub id: String,
    #[serde(default)]
    pub version: Option<String>,
}

fn default_chocolatey_nix_tool() -> String {
    "nixpkgs#chocolatey".to_owned()
}

fn default_chocolatey_api_key_env() -> String {
    "CHOCOLATEY_API_KEY".to_owned()
}

fn default_chocolatey_api_key_secret() -> String {
    "chocolatey_api_key".to_owned()
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ChocolateyPushConfig {
    #[serde(default = "default_chocolatey_push_source")]
    pub source: String,
}

impl Default for ChocolateyPushConfig {
    fn default() -> Self {
        Self {
            source: default_chocolatey_push_source(),
        }
    }
}

fn default_chocolatey_push_source() -> String {
    "https://push.chocolatey.org/".to_owned()
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScoopConfig {
    /// Scoop manifest name; if omitted, derived from Cargo package name.
    pub name: Option<String>,

    /// Bucket repo URL. Required when `[scoop]` is present.
    pub bucket_url: String,

    /// Actions secret sourced into `SCOOP_BUCKET_TOKEN`.
    #[serde(default = "default_scoop_bucket_token_secret")]
    pub bucket_token_secret: String,

    /// Manifest description. If omitted, derived from Cargo metadata.
    pub description: Option<String>,

    /// Manifest homepage. If omitted, derived from Cargo metadata.
    pub homepage: Option<String>,

    /// Manifest license. If omitted, derived from Cargo metadata.
    pub license: Option<String>,

    /// Codeberg/GitHub `<owner>/<repo>` for release downloads.
    pub download_repo: String,

    /// Archive filename pattern with `{name}`, `{version}`, `{arch}`.
    #[serde(default = "default_windows_archive_pattern")]
    pub archive_pattern: String,

    /// Binaries to expose. If omitted, defaults to `[name]`.
    #[serde(default)]
    pub binaries: Vec<String>,

    /// Per-architecture enable flags. Each defaults to true.
    #[serde(default)]
    pub architectures: ScoopArchSet,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScoopArchSet {
    #[serde(default = "default_true")]
    pub x64: bool,
    #[serde(default = "default_true")]
    pub arm64: bool,
}

impl ScoopArchSet {
    pub fn any_enabled(&self) -> bool {
        self.x64 || self.arm64
    }
}

impl Default for ScoopArchSet {
    fn default() -> Self {
        Self {
            x64: true,
            arm64: true,
        }
    }
}

fn default_scoop_bucket_token_secret() -> String {
    "SCOOP_BUCKET_TOKEN".to_owned()
}

impl HomebrewPlatformsConfig {
    pub fn any_enabled(&self) -> bool {
        self.darwin_arm || self.darwin_intel || self.linux_arm || self.linux_intel
    }
}

impl Default for HomebrewPlatformsConfig {
    fn default() -> Self {
        Self {
            darwin_arm: true,
            darwin_intel: false,
            linux_arm: true,
            linux_intel: true,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_aur_arch() -> String {
    "x86_64".to_owned()
}

fn default_aur_ssh_remote() -> String {
    "ssh://aur@aur.archlinux.org".to_owned()
}

fn default_aur_ssh_key_secret() -> String {
    "AUR_SSH_KEY".to_owned()
}

fn default_aur_source_archive_pattern() -> String {
    "{repo}-{version}.tar.gz".to_owned()
}

fn default_aur_binary_archive_pattern() -> String {
    "{name}-{version}-x86_64-linux.tar.gz".to_owned()
}

fn default_codeberg_api_base() -> String {
    "https://codeberg.org/api/v1".to_owned()
}

fn default_codeberg_token_secret() -> String {
    "codeberg_token".to_owned()
}

fn default_github_api_base() -> String {
    "https://api.github.com".to_owned()
}

fn default_github_token_secret() -> String {
    "GITHUB_TOKEN".to_owned()
}

fn default_pages_source_branch() -> String {
    "trunk".to_owned()
}

fn default_pages_deploy_app() -> String {
    ".#deploy-pages".to_owned()
}

fn default_pages_site_output() -> String {
    ".#site".to_owned()
}

fn default_copr_spec_path() -> Option<String> {
    None
}

fn default_apt_branch() -> String {
    "pages".to_owned()
}

fn default_apt_distribution() -> String {
    "stable".to_owned()
}

fn default_apt_debian_release() -> String {
    "bookworm".to_owned()
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "Serde defaults must return the field's Option type"
)]
fn default_aur_doc_changelog() -> Option<String> {
    Some("CHANGELOG.md".to_owned())
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "Serde defaults must return the field's Option type"
)]
fn default_aur_license_file() -> Option<String> {
    Some("LICENSE".to_owned())
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "Serde defaults must return the field's Option type"
)]
fn default_aur_readme() -> Option<String> {
    Some("README.md".to_owned())
}

/// `[aur]` — Arch User Repository packaging across source/binary/VCS flavors.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AurConfig {
    /// pkgbase / source pkgname; if omitted, derived from the Cargo package name.
    pub name: Option<String>,
    /// `pkgdesc`; if omitted, derived from Cargo metadata.
    pub description: Option<String>,
    /// Project `url`; if omitted, derived from Cargo package homepage.
    pub url: Option<String>,
    /// SPDX `license`; if omitted, derived from Cargo metadata.
    pub license: Option<String>,
    /// Maintainer line, e.g. `Name <email>`. Emitted as a `# Maintainer:` comment.
    pub maintainer: Option<String>,
    /// Maintainer `OpenPGP` fingerprint, emitted as a `# Maintainer GPG key:` comment.
    pub maintainer_gpg: Option<String>,
    #[serde(default = "default_aur_arch")]
    pub arch: String,
    /// Runtime `depends`.
    #[serde(default)]
    pub depends: Vec<String>,
    /// Build-time `makedepends` for the source/VCS flavors (e.g. cargo, rust, cmake).
    #[serde(default)]
    pub makedepends: Vec<String>,
    /// Minimum glibc for the `-bin` flavor; when set, `glibc` becomes `glibc>=<min>`.
    pub bin_glibc_min: Option<String>,
    /// Binaries installed into `/usr/bin`. If omitted, defaults to `[name]`.
    #[serde(default)]
    pub binaries: Vec<String>,
    /// Extra non-binary install assets (desktop/icon/metainfo, ...).
    #[serde(default)]
    pub assets: Vec<AurAsset>,
    /// `LICENSE` file installed into `/usr/share/licenses/<pkg>/`.
    #[serde(default = "default_aur_license_file")]
    pub license_file: Option<String>,
    /// README installed into `/usr/share/doc/<pkg>/`.
    #[serde(default = "default_aur_readme")]
    pub readme: Option<String>,
    /// CHANGELOG installed into `/usr/share/doc/<pkg>/`.
    #[serde(default = "default_aur_doc_changelog")]
    pub changelog: Option<String>,
    /// Codeberg/GitHub `<owner>/<repo>` used for release-download source URLs.
    pub download_repo: String,
    /// Source tarball pattern with `{repo}`, `{version}`.
    #[serde(default = "default_aur_source_archive_pattern")]
    pub source_archive_pattern: String,
    /// Prebuilt-binary archive pattern with `{name}`, `{version}`.
    #[serde(default = "default_aur_binary_archive_pattern")]
    pub binary_archive_pattern: String,
    /// `git+` source URL for the `-git` flavor; defaults to `https://<host>/<repo>.git`.
    pub git_url: Option<String>,
    /// Which flavors to emit. Each defaults to true.
    #[serde(default)]
    pub flavors: AurFlavors,
    /// SSH remote base for publishing, e.g. `ssh://aur@aur.archlinux.org`.
    #[serde(default = "default_aur_ssh_remote")]
    pub ssh_remote: String,
    /// CI secret holding the AUR SSH private key.
    #[serde(default = "default_aur_ssh_key_secret")]
    pub ssh_key_secret: String,
    /// Skip AUR publishing for prerelease versions.
    #[serde(default = "default_true")]
    pub stable_only: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AurAsset {
    /// Source path relative to the extracted tree.
    pub source: String,
    /// Install destination under `$pkgdir`.
    pub dest: String,
    /// Install mode; defaults to `644`.
    #[serde(default = "default_asset_mode")]
    pub mode: String,
}

fn default_asset_mode() -> String {
    "644".to_owned()
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AurFlavors {
    #[serde(default = "default_true")]
    pub source: bool,
    #[serde(default = "default_true")]
    pub bin: bool,
    #[serde(default = "default_true")]
    pub git: bool,
}

impl AurFlavors {
    pub fn any_enabled(&self) -> bool {
        self.source || self.bin || self.git
    }
}

impl Default for AurFlavors {
    fn default() -> Self {
        Self {
            source: true,
            bin: true,
            git: true,
        }
    }
}

/// `[copr]` — Fedora COPR packaging (RPM spec + `.copr/Makefile` SRPM build).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CoprConfig {
    /// `%global crate` / `Name`; if omitted, derived from the Cargo package name.
    pub name: Option<String>,
    /// `Summary`; if omitted, derived from Cargo metadata.
    pub summary: Option<String>,
    /// Longer `%description` prose; if omitted, falls back to the summary.
    pub description: Option<String>,
    /// SPDX `License`; if omitted, derived from Cargo metadata.
    pub license: Option<String>,
    /// Project `URL`; if omitted, derived from Cargo package homepage.
    pub url: Option<String>,
    /// Codeberg/GitHub `<owner>/<repo>` used for the source-archive URL.
    pub download_repo: String,
    /// `BuildRequires` entries.
    #[serde(default)]
    pub build_requires: Vec<String>,
    /// Binaries installed by `%install` into `%{_bindir}`. Defaults to `[name]`.
    #[serde(default)]
    pub binaries: Vec<String>,
    /// Spec path relative to the workspace root; defaults to `<name>.spec`.
    #[serde(default = "default_copr_spec_path")]
    pub spec_path: Option<String>,
    /// COPR SCM Makefile relative to the workspace root.
    #[serde(default = "default_copr_makefile_path")]
    pub makefile_path: String,
    /// Shared SRPM staging directory relative to the workspace root.
    #[serde(default = "default_copr_srpm_dir")]
    pub srpm_dir: String,
    /// COPR project for stable releases, e.g. `owner/project`.
    pub project: Option<String>,
    /// COPR project for prereleases; defaults to `<project>-testing`.
    pub testing_project: Option<String>,
    #[serde(default = "default_copr_login_secret")]
    pub login_secret: String,
    #[serde(default = "default_copr_username_secret")]
    pub username_secret: String,
    #[serde(default = "default_copr_token_secret")]
    pub token_secret: String,
    /// Nix installable that provides `copr-cli` for publish steps.
    #[serde(default = "default_copr_nix_tool")]
    pub nix_tool: String,
}

fn default_copr_login_secret() -> String {
    "copr_login".to_owned()
}

fn default_copr_makefile_path() -> String {
    ".copr/Makefile".to_owned()
}

fn default_copr_srpm_dir() -> String {
    "srpms".to_owned()
}

fn default_copr_username_secret() -> String {
    "copr_username".to_owned()
}

fn default_copr_token_secret() -> String {
    "copr_token".to_owned()
}

fn default_copr_nix_tool() -> String {
    "nixpkgs#copr-cli".to_owned()
}

/// `[apt]` — Debian packaging published via reprepro to a Codeberg Pages repo.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AptConfig {
    /// Git remote of the apt repository, e.g.
    /// `ssh://git@codeberg.org/<owner>/<name>-apt.git`.
    pub repo_url: String,
    /// Public URL served by the package repository deployment.
    #[serde(default)]
    pub public_url: Option<String>,
    /// Pages deployment settings for a repository-backed APT site.
    #[serde(default)]
    pub pages: AptPagesConfig,
    /// Branch served by Codeberg Pages.
    #[serde(default = "default_apt_branch")]
    pub branch: String,
    /// reprepro `Codename`/distribution, e.g. `stable`.
    #[serde(default = "default_apt_distribution")]
    pub distribution: String,
    /// Human label for the `Origin`/`Label`; defaults to the package name.
    pub label: Option<String>,
    /// reprepro architectures line; defaults to `amd64`.
    #[serde(default = "default_apt_architectures")]
    pub architectures: String,
    /// reprepro components line; defaults to `main`.
    #[serde(default = "default_apt_components")]
    pub components: String,
    /// Debian release used by legacy downstream configuration.
    ///
    /// Generated release flows build Debian packages through the project
    /// devshell and `cargo-deb`; they do not require debootstrap or sudo.
    #[serde(default = "default_apt_debian_release")]
    pub debian_release: String,
    /// Cargo packages built with `cargo deb -p <pkg>`.
    #[serde(default)]
    pub packages: Vec<String>,
    /// Legacy Debian build dependencies retained for configuration
    /// compatibility. Generated local release flows do not create a chroot.
    #[serde(default)]
    pub build_deps: Vec<String>,
    /// `cargo-deb` version expected by legacy downstream configuration.
    #[serde(default = "default_cargo_deb_version")]
    pub cargo_deb_version: String,
    #[serde(default = "default_apt_gpg_key_secret")]
    pub gpg_key_secret: String,
    #[serde(default = "default_apt_gpg_key_id_secret")]
    pub gpg_key_id_secret: String,
    #[serde(default = "default_apt_gpg_passphrase_secret")]
    pub gpg_passphrase_secret: String,
    #[serde(default = "default_apt_ssh_key_secret")]
    pub ssh_key_secret: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AptPagesConfig {
    /// Pages provider used by `simit init apt-repo`.
    #[serde(default = "default_apt_pages_provider")]
    pub provider: String,
    /// Runner label for the tiny Pages deployment workflow.
    #[serde(default)]
    pub runner: Option<String>,
}

impl Default for AptPagesConfig {
    fn default() -> Self {
        Self {
            provider: default_apt_pages_provider(),
            runner: None,
        }
    }
}

fn default_apt_pages_provider() -> String {
    "codeberg-git-pages".to_owned()
}

fn default_apt_architectures() -> String {
    "amd64".to_owned()
}

fn default_apt_components() -> String {
    "main".to_owned()
}

fn default_apt_gpg_key_secret() -> String {
    "apt_repo_gpg_key".to_owned()
}

fn default_apt_gpg_key_id_secret() -> String {
    "apt_repo_gpg_key_id".to_owned()
}

fn default_apt_gpg_passphrase_secret() -> String {
    "apt_repo_gpg_passphrase".to_owned()
}

fn default_apt_ssh_key_secret() -> String {
    "apt_repo_ssh_key".to_owned()
}

fn default_cargo_deb_version() -> String {
    "2.5.0".to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedHomebrew {
    pub tag_prefix: crate::release_identity::TagPrefix,
    pub name: String,
    pub binaries: Vec<String>,
    pub tap_url: String,
    pub tap_token_secret: String,
    pub description: String,
    pub homepage: String,
    pub license: String,
    pub download_repo: String,
    pub archive_pattern: String,
    pub platforms: HomebrewPlatformsConfig,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct HomebrewOverrides<'a> {
    pub name: Option<&'a str>,
    pub binaries: Option<&'a [String]>,
    pub tap_url: Option<&'a str>,
    pub description: Option<&'a str>,
    pub homepage: Option<&'a str>,
    pub license: Option<&'a str>,
    pub download_repo: Option<&'a str>,
    pub archive_pattern: Option<&'a str>,
    pub disabled_platforms: &'a [String],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedChocolatey {
    pub tag_prefix: crate::release_identity::TagPrefix,
    /// Release host the archives are downloaded from.
    pub platform: Platform,
    pub name: String,
    pub id: String,
    pub title: String,
    pub authors: Option<String>,
    pub description: String,
    pub summary: Option<String>,
    pub project_url: String,
    pub license_url: Option<String>,
    pub icon_url: Option<String>,
    pub package_source_url: Option<String>,
    pub docs_url: Option<String>,
    pub bug_tracker_url: Option<String>,
    pub project_source_url: Option<String>,
    pub tags: Option<String>,
    pub release_notes_url: Option<String>,
    pub download_repo: String,
    pub archive_pattern: String,
    pub push: ChocolateyPushConfig,
    pub nix_tool: String,
    pub api_key_env: String,
    pub api_key_secret: String,
    pub api_key_from_runner: bool,
    pub dependencies: Vec<ChocolateyDependency>,
    pub shortcuts: Vec<ChocolateyShortcut>,
    pub gui_exes: Vec<String>,
}

/// `[winget]` with Cargo-metadata fallbacks applied, for the generated
/// winget-pkgs manifests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWinget {
    pub package_id: String,
    pub download_repo: String,
    pub zip_archive: String,
    pub arm64_zip_archive: Option<String>,
    pub token_secret: String,
    pub publisher: String,
    pub package_name: String,
    pub license: Option<String>,
    pub license_url: Option<String>,
    pub short_description: Option<String>,
    pub homepage: Option<String>,
    pub binary: String,
    pub command: String,
    pub dependencies: Vec<String>,
    /// Empty means the single `binary`/`command` entry.
    pub files: Vec<WingetFile>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ChocolateyOverrides<'a> {
    pub name: Option<&'a str>,
    pub id: Option<&'a str>,
    pub title: Option<&'a str>,
    pub authors: Option<&'a str>,
    pub description: Option<&'a str>,
    pub summary: Option<&'a str>,
    pub project_url: Option<&'a str>,
    pub license_url: Option<&'a str>,
    pub icon_url: Option<&'a str>,
    pub package_source_url: Option<&'a str>,
    pub docs_url: Option<&'a str>,
    pub bug_tracker_url: Option<&'a str>,
    pub project_source_url: Option<&'a str>,
    pub tags: Option<&'a str>,
    pub release_notes_url: Option<&'a str>,
    pub download_repo: Option<&'a str>,
    pub archive_pattern: Option<&'a str>,
    pub push_source: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedScoop {
    pub tag_prefix: crate::release_identity::TagPrefix,
    pub name: String,
    pub bucket_url: String,
    pub bucket_token_secret: String,
    pub description: String,
    pub homepage: String,
    pub license: String,
    pub download_repo: String,
    pub archive_pattern: String,
    pub binaries: Vec<String>,
    pub architectures: ScoopArchSet,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ScoopOverrides<'a> {
    pub name: Option<&'a str>,
    pub bucket_url: Option<&'a str>,
    pub description: Option<&'a str>,
    pub homepage: Option<&'a str>,
    pub license: Option<&'a str>,
    pub download_repo: Option<&'a str>,
    pub archive_pattern: Option<&'a str>,
    pub binaries: Option<&'a [String]>,
    pub disabled_architectures: &'a [String],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAur {
    pub tag_prefix: crate::release_identity::TagPrefix,
    pub name: String,
    pub description: String,
    pub url: String,
    pub license: String,
    pub maintainer: Option<String>,
    pub maintainer_gpg: Option<String>,
    pub arch: String,
    pub depends: Vec<String>,
    pub makedepends: Vec<String>,
    pub bin_glibc_min: Option<String>,
    pub binaries: Vec<String>,
    pub assets: Vec<AurAsset>,
    pub license_file: Option<String>,
    pub readme: Option<String>,
    pub changelog: Option<String>,
    pub download_repo: String,
    /// Repository basename (the `<repo>` of `<owner>/<repo>`).
    pub repo: String,
    pub source_archive_pattern: String,
    pub binary_archive_pattern: String,
    pub git_url: String,
    pub flavors: AurFlavors,
    pub ssh_remote: String,
    pub ssh_key_secret: String,
    pub stable_only: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AurOverrides<'a> {
    pub name: Option<&'a str>,
    pub description: Option<&'a str>,
    pub url: Option<&'a str>,
    pub license: Option<&'a str>,
    pub download_repo: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCopr {
    pub name: String,
    pub summary: String,
    pub description: String,
    pub license: String,
    pub url: String,
    pub download_repo: String,
    pub repo: String,
    pub build_requires: Vec<String>,
    pub binaries: Vec<String>,
    pub spec_path: String,
    pub makefile_path: String,
    pub srpm_dir: String,
    pub project: Option<String>,
    pub testing_project: Option<String>,
    pub login_secret: String,
    pub username_secret: String,
    pub token_secret: String,
    pub nix_tool: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CoprOverrides<'a> {
    pub name: Option<&'a str>,
    pub summary: Option<&'a str>,
    pub description: Option<&'a str>,
    pub license: Option<&'a str>,
    pub url: Option<&'a str>,
    pub download_repo: Option<&'a str>,
    pub project: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedApt {
    pub label: String,
    pub repo_url: String,
    pub public_url: Option<String>,
    pub pages_provider: String,
    pub pages_runner: Option<String>,
    pub branch: String,
    pub distribution: String,
    pub architectures: String,
    pub components: String,
    pub debian_release: String,
    pub packages: Vec<String>,
    pub build_deps: Vec<String>,
    pub cargo_deb_version: String,
    pub gpg_key_secret: String,
    pub gpg_key_id_secret: String,
    pub gpg_passphrase_secret: String,
    pub ssh_key_secret: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AptOverrides<'a> {
    pub repo_url: Option<&'a str>,
    pub label: Option<&'a str>,
    pub public_url: Option<&'a str>,
}

impl ProjectConfig {
    pub fn load(workspace_root: &Path) -> Result<Self> {
        let sources = Self::load_sources(workspace_root)?;
        match sources.as_slice() {
            [] => Ok(Self::default()),
            [source] => {
                source.config.validate_common()?;
                Ok(source.config.clone())
            }
            _ => {
                let labels = sources
                    .iter()
                    .map(|source| source.label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!(
                    "multiple simit project config sources found ({labels}); keep exactly one of simit.toml, Cargo.toml [workspace.metadata.simit], Cargo.toml [package.metadata.simit], or flake outputs.simitConfig"
                )
            }
        }
    }

    fn validate_qualified_by(&self) -> Result<()> {
        let Some(slug) = &self.ci.qualified_by else {
            return Ok(());
        };
        let segment = |s: &str| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        };
        if !slug
            .split_once('/')
            .is_some_and(|(owner, repo)| segment(owner) && segment(repo))
        {
            bail!("simit project config: [ci].qualified_by must be a GitHub `owner/repo` slug");
        }
        if self.ci.platform.is_some_and(|p| p != Platform::Github)
            || self.ci.provider.is_some_and(|p| p != CiProvider::Actions)
        {
            bail!("simit project config: [ci].qualified_by requires GitHub Actions");
        }
        for (conflict, name) in [
            (self.monorepo.is_some(), "[monorepo]"),
            (!self.ci.nix_builds.is_empty(), "[ci].nix_builds"),
            (!self.ci.required_gates.is_empty(), "[[ci.required_gates]]"),
            (self.ci.publish_crates, "[ci].publish_crates"),
        ] {
            if conflict {
                bail!(
                    "simit project config: [ci].qualified_by delegates qualification and cannot be combined with {name}"
                );
            }
        }
        Ok(())
    }

    fn validate_common(&self) -> Result<()> {
        crate::render::workflow_templates::validate_config(&self.ci)?;
        if let Some(policy) = &self.review_policy {
            policy.validate()?;
            if self.ci.platform.is_some_and(|p| p != Platform::Github)
                || self.ci.provider.is_some_and(|p| p != CiProvider::Actions)
            {
                bail!("[review_policy] requires GitHub Actions");
            }
        }
        if let Some(monorepo) = &self.monorepo {
            monorepo.validate()?;
        }
        self.validate_qualified_by()?;
        if let Some(review) = &self.review {
            review.validate()?;
        }
        if self.ci.workspace && !self.ci.packages.is_empty() {
            bail!("simit project config: [ci].workspace cannot be true when [ci].packages is set");
        }
        if let Some(command) = &self.ci.check_command
            && (command.trim().is_empty() || command.contains(['\n', '\r']))
        {
            bail!(
                "simit project config: [ci].check_command must be a non-empty single-line command"
            );
        }
        if self.ci.with_nix_cargo_cache && self.ci.runtime == Some(Runtime::Cargo) {
            bail!("simit project config: [ci].with_nix_cargo_cache requires runtime = \"nix\"");
        }
        validate_nonempty_strings("simit project config: [ci].packages", &self.ci.packages)?;
        validate_nonempty_strings("simit project config: [ci].nix_builds", &self.ci.nix_builds)?;
        validate_event_patterns("[ci].push_branches", &self.ci.push_branches)?;
        validate_nix_build_config(self)?;
        if let Some(custody) = &self.ci.custody {
            custody.validate()?;
            if self.ci.platform.is_some_and(|p| p != Platform::Github)
                || self.ci.provider.is_some_and(|p| p != CiProvider::Actions)
            {
                bail!("[ci.custody] requires GitHub Actions");
            }
        }
        if let Some(cache) = &self.ci.cache {
            for endpoint in &cache.substituters {
                let parsed =
                    reqwest::Url::parse(endpoint).context("[ci.cache] invalid substituter URL")?;
                if parsed.scheme() != "https"
                    || parsed.host_str().is_none()
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                    || parsed.query().is_some()
                    || parsed.fragment().is_some()
                    || endpoint.chars().any(char::is_whitespace)
                {
                    bail!("[ci.cache] substituters must be credential-free HTTPS endpoints");
                }
            }
            for key in &cache.trusted_public_keys {
                if !key.contains(':')
                    || key.chars().any(char::is_whitespace)
                    || key.starts_with(':')
                    || key.ends_with(':')
                {
                    bail!("[ci.cache] trusted_public_keys must be nonempty Nix cache keys");
                }
            }
        }
        if self
            .ci
            .nix_builds
            .iter()
            .any(|installable| installable.contains('\n') || installable.contains('\r'))
        {
            bail!("simit project config: [ci].nix_builds must contain single-line installables");
        }
        validate_runner_label_opt("[ci].runner", self.ci.runner.as_deref())?;
        validate_runner_label_opt("[ci].windows_runner", self.ci.windows_runner.as_deref())?;
        validate_nix_system_runners(&self.ci)?;
        validate_runner_profile(&self.ci)?;
        if let Some(token_secret) = self
            .release
            .attic
            .as_ref()
            .and_then(|attic| attic.token_secret.as_deref())
        {
            validate_github_actions_secret_identifier(
                "simit project config: [release.attic].token_secret",
                token_secret,
            )?;
        }
        if self.release.artifacts.minisign_pub.contains("${{") {
            bail!(
                "simit project config: [release.artifacts].minisign_pub must not contain Actions expressions"
            );
        }
        self.release.artifacts.validate_extract()?;
        self.release.artifacts.validate_cargo()?;
        self.release.artifacts.validate_release_bundles()?;
        if let Some(windows) = &self.release.windows_signing {
            windows.validate()?;
        }
        if let Some(netrc_secret) = &self.release.artifacts.netrc_secret {
            validate_github_actions_secret_identifier(
                "simit project config: [release.artifacts].netrc_secret",
                netrc_secret,
            )?;
        }
        if let Some(pypi) = &self.release.pypi {
            validate_secret_name(
                "simit project config: [release.pypi].token_secret",
                &pypi.token_secret,
            )?;
        }
        if let Some(prebuild) = &self.prebuild {
            prebuild.validate_qualification()?;
            if prebuild.runs_on_crow()
                && (prebuild.release_archives
                    || !prebuild.system_runners.is_empty()
                    || !prebuild.push_branches.is_empty())
            {
                bail!(
                    "simit project config: [prebuild] provider = \"crow\" supports neither release_archives, system_runners nor push_branches"
                );
            }
            if !prebuild.runs_on_crow() && !prebuild.qualify.is_empty() {
                bail!("simit project config: [prebuild].qualify requires provider = \"crow\"");
            }
            validate_nonempty_strings(
                "simit project config: [prebuild].qualify",
                &prebuild.qualify,
            )?;
            if prebuild.runs_on_crow() && prebuild.nix_builds.is_empty() {
                bail!(
                    "simit project config: [prebuild] provider = \"crow\" requires its own [prebuild].nix_builds"
                );
            }
            if !prebuild.runs_on_crow() && prebuild.effective_system_runners(&self.ci).is_empty() {
                bail!(
                    "simit project config: [prebuild] requires [prebuild.system_runners] or [ci.nix_system_runners]"
                );
            }
            validate_system_runner_map(
                "simit project config: [prebuild].system_runners",
                &prebuild.system_runners,
            )?;
            validate_nonempty_strings(
                "simit project config: [prebuild].nix_builds",
                &prebuild.nix_builds,
            )?;
            validate_event_patterns("[prebuild].push_branches", &prebuild.push_branches)?;
            if prebuild
                .nix_builds
                .iter()
                .chain(&prebuild.qualify)
                .any(|installable| installable.contains('\n') || installable.contains('\r'))
            {
                bail!(
                    "simit project config: [prebuild].nix_builds and qualify must contain single-line installables"
                );
            }
            if prebuild.effective_nix_builds(&self.ci).is_empty()
                && !prebuild.release_archives
                && prebuild.attic_app.is_none()
            {
                bail!(
                    "simit project config: [prebuild] requires [prebuild].nix_builds, [ci].nix_builds, release_archives = true, or attic_app"
                );
            }
            if prebuild.release_archives
                && self
                    .release
                    .artifacts
                    .effective_nix_bundle_attrs()
                    .is_empty()
            {
                bail!(
                    "simit project config: [prebuild].release_archives requires release.artifacts Nix bundle outputs"
                );
            }
            if prebuild.release_archives && !self.release.artifacts.platforms.is_empty() {
                bail!(
                    "simit project config: [prebuild].release_archives builds one archive set for the workflow's own system, so it cannot serve [release.artifacts].platforms; set release_archives = false to build the per-system bundle matrix, or drop platforms"
                );
            }
            if prebuild.publish_attic {
                let attic_app = prebuild.attic_app.as_deref().context(
                    "simit project config: [prebuild].publish_attic requires [prebuild].attic_app",
                )?;
                validate_nonempty_string("simit project config: [prebuild].attic_app", attic_app)?;
                let attic = self.release.attic.as_ref().context(
                    "simit project config: [prebuild].publish_attic requires [release.attic]",
                )?;
                attic.token_secret.as_deref().context(
                    "simit project config: [prebuild].publish_attic requires [release.attic].token_secret",
                )?;
            }
        }
        if let Some(image) = &self.ci.crow.image {
            validate_nonempty_string("simit project config: [ci.crow].image", image)?;
        }
        if let Some(image) = &self.ci.crow.nix_image {
            validate_nonempty_string("simit project config: [ci.crow].nix_image", image)?;
        }
        if let Some(base) = &self.ci.crow.workspace_base {
            validate_nonempty_string("simit project config: [ci.crow].workspace_base", base)?;
        }
        for (key, value) in &self.ci.crow.labels {
            if key.trim().is_empty()
                || value.trim().is_empty()
                || key.contains('\n')
                || value.contains('\n')
            {
                bail!(
                    "simit project config: [ci.crow].labels must contain non-empty single-line keys and values"
                );
            }
        }
        for (name, variable) in &self.ci.crow.variables {
            validate_nonempty_string("simit project config: [ci.crow.variables] name", name)?;
            if let Some(description) = &variable.description {
                validate_nonempty_string(
                    "simit project config: [ci.crow.variables].description",
                    description,
                )?;
            }
            validate_nonempty_strings(
                "simit project config: [ci.crow.variables].options",
                &variable.options,
            )?;
            if let Some(default) = &variable.default {
                validate_nonempty_string(
                    "simit project config: [ci.crow.variables].default",
                    default,
                )?;
            }
        }
        validate_nonempty_strings(
            "simit project config: [flake.expected_outputs].packages",
            &self.flake.expected_outputs.packages,
        )?;
        validate_nonempty_strings(
            "simit project config: [flake.expected_outputs].apps",
            &self.flake.expected_outputs.apps,
        )?;
        validate_nonempty_strings(
            "simit project config: [flake.expected_outputs].dev_shells",
            &self.flake.expected_outputs.dev_shells,
        )?;
        validate_nonempty_strings(
            "simit project config: [flake.expected_outputs].checks",
            &self.flake.expected_outputs.checks,
        )?;
        validate_nonempty_strings(
            "simit project config: [flake.expected_outputs].top_level",
            &self.flake.expected_outputs.top_level,
        )?;
        validate_nonempty_strings(
            "simit project config: [ci].required_secrets",
            &self.ci.required_secrets,
        )?;
        for name in &self.ci.required_env {
            validate_environment_name("simit project config: [ci].required_env", name)?;
        }
        validate_nonempty_strings(
            "simit project config: [ci].extra_setup",
            &self.ci.extra_setup,
        )?;
        if let Some(secret) = &self.ci.pypi_token_secret {
            validate_secret_name("simit project config: [ci].pypi_token_secret", secret)?;
        }
        if self.ci.pypi_trusted_publishing && self.ci.pypi_token_secret.is_some() {
            bail!(
                "simit project config: [ci].pypi_trusted_publishing and [ci].pypi_token_secret are mutually exclusive"
            );
        }
        validate_required_gates(&self.ci)?;
        validate_target_smokes(&self.ci)?;
        validate_native_tests(&self.ci)?;
        validate_local_gate_steps(&self.ci)?;
        let ci = &self.ci;
        let crow = &ci.crow;
        if let Some(runtime) = ci.runtime {
            crow.validate_runtime(runtime)?;
        }
        crow.validate_step_runners(!ci.step_runners.is_empty())?;
        if crow.combine_steps && (crow.check_command.is_some() || ci.check_command.is_some()) {
            bail!("[ci.crow].combine_steps cannot be combined with check_command");
        }
        if crow.shallow_clone && crow.skip_clone {
            bail!("[ci.crow].shallow_clone and skip_clone are mutually exclusive");
        }
        if crow.build_jobs == Some(0) {
            bail!("[ci.crow].build_jobs must be at least 1");
        }
        if !ci.format_excludes.is_empty() && !ci.format_all_rust_files {
            bail!("[ci].format_excludes requires format_all_rust_files = true");
        }
        for (label, values) in [
            (
                "[ci].exclude_packages",
                ci.exclude_packages
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
            ),
            (
                "[ci].package_features keys",
                ci.package_features.keys().map(String::as_str).collect(),
            ),
            (
                "[ci].package_features values",
                ci.package_features
                    .values()
                    .flatten()
                    .map(String::as_str)
                    .collect(),
            ),
            (
                "[ci].format_excludes",
                ci.format_excludes.iter().map(String::as_str).collect(),
            ),
            (
                "[ci.crow].paths_include",
                crow.paths_include.iter().map(String::as_str).collect(),
            ),
            (
                "[ci.crow].paths_exclude",
                crow.paths_exclude.iter().map(String::as_str).collect(),
            ),
            (
                "[ci.crow].cargo_home",
                crow.cargo_home.as_deref().into_iter().collect(),
            ),
        ] {
            for entry in values {
                if entry.trim().is_empty() || entry.contains(['\n', '\r', '\0']) {
                    bail!("{label} must contain only non-empty single-line strings");
                }
            }
        }
        if let Some(cache) = &crow.sccache {
            if let Some(secret) = &cache.secret {
                validate_secret_name("[ci.crow.sccache].secret", secret)?;
                if ci.required_secrets.contains(secret)
                    || ci.extra_env.contains_key(secret)
                    || secret == "RUSTC_WRAPPER"
                {
                    bail!(
                        "[ci.crow.sccache].secret must not duplicate a required_secret, env key or RUSTC_WRAPPER"
                    );
                }
            }
            for (key, value) in &cache.env {
                validate_secret_name("[ci.crow.sccache].env key", key)?;
                if key == "RUSTC_WRAPPER"
                    || cache.secret.as_ref() == Some(key)
                    || ci.required_secrets.contains(key)
                    || crow.check_secret.as_ref() == Some(key)
                    || crow.check_push_secret.as_ref() == Some(key)
                {
                    bail!(
                        "[ci.crow.sccache].env key `{key}` must not duplicate RUSTC_WRAPPER or a secret"
                    );
                }
                if value.contains(['\n', '\r', '\0']) {
                    bail!("[ci.crow.sccache].env value for `{key}` must be single-line");
                }
            }
        }
        if self
            .ci
            .crow
            .check_command
            .as_ref()
            .is_some_and(|command| command.trim().is_empty() || command.contains(['\n', '\r']))
        {
            bail!(
                "simit project config: [ci.crow].check_command must be a non-empty single-line command"
            );
        }
        if self.ci.crow.check_push_secret.is_some() && self.ci.crow.check_secret.is_some() {
            bail!(
                "simit project config: [ci.crow].check_secret and check_push_secret are mutually exclusive"
            );
        }
        for (key, secret) in [
            ("check_push_secret", &self.ci.crow.check_push_secret),
            ("check_secret", &self.ci.crow.check_secret),
        ] {
            let Some(secret) = secret else { continue };
            validate_secret_name(&format!("simit project config: [ci.crow].{key}"), secret)?;
            if self.ci.crow.check_command.is_none() {
                bail!("simit project config: [ci.crow].{key} requires check_command");
            }
            if self.ci.required_secrets.contains(secret) {
                bail!(
                    "simit project config: [ci.crow].{key} must not also be a global required_secret"
                );
            }
        }
        if self.ci.publish_strategy != PublishStrategy::Members && !self.ci.publish_crates {
            bail!(
                "simit project config: [ci].publish_strategy = {:?} requires [ci].publish_crates = true",
                self.ci.publish_strategy.as_str()
            );
        }
        if let Some(pages) = &self.ci.pages {
            validate_owner_repo("simit project config: [ci.pages].repo", &pages.repo)?;
            if let Some(canonical_domain) = &pages.canonical_domain {
                validate_nonempty_string(
                    "simit project config: [ci.pages].canonical_domain",
                    canonical_domain,
                )?;
            }
            validate_nonempty_string(
                "simit project config: [ci.pages].site_output",
                &pages.site_output,
            )?;
            validate_nonempty_string(
                "simit project config: [ci.pages].token_secret",
                &pages.token_secret,
            )?;
            validate_nonempty_string(
                "simit project config: [ci.pages].source_branch",
                &pages.source_branch,
            )?;
            validate_nonempty_string(
                "simit project config: [ci.pages].deploy_app",
                &pages.deploy_app,
            )?;
        }
        if let Some(vscode) = &self.vscode {
            validate_nonempty_string(
                "simit project config: [vscode].extension_dir",
                &vscode.extension_dir,
            )?;
            validate_runner_label_opt("[vscode].runner", vscode.runner.as_deref())?;
            if let Some(codeberg_repo) = &vscode.codeberg_repo {
                validate_owner_repo(
                    "simit project config: [vscode].codeberg_repo",
                    codeberg_repo,
                )?;
            }
            validate_nonempty_string(
                "simit project config: [vscode].codeberg_api_base",
                &vscode.codeberg_api_base,
            )?;
            validate_nonempty_string(
                "simit project config: [vscode].codeberg_token_secret",
                &vscode.codeberg_token_secret,
            )?;
            validate_nonempty_string(
                "simit project config: [vscode].vsce_pat_file_env",
                &vscode.vsce_pat_file_env,
            )?;
            validate_nonempty_string(
                "simit project config: [vscode].ovsx_pat_file_env",
                &vscode.ovsx_pat_file_env,
            )?;
            validate_nonempty_string(
                "simit project config: [vscode].vsce_pat_secret",
                &vscode.vsce_pat_secret,
            )?;
            validate_nonempty_string(
                "simit project config: [vscode].ovsx_pat_secret",
                &vscode.ovsx_pat_secret,
            )?;
            validate_github_environment_name(
                "simit project config: [vscode].environment",
                &vscode.environment,
            )?;
            validate_nonempty_string(
                "simit project config: [vscode].package_command",
                &vscode.package_command,
            )?;
            if let Some(cargo_package) = &vscode.cargo_package {
                validate_nonempty_string(
                    "simit project config: [vscode].cargo_package",
                    cargo_package,
                )?;
            }
            validate_nonempty_strings(
                "simit project config: [vscode].prepublish_commands",
                &vscode.prepublish_commands,
            )?;
        }
        if let Some(jetbrains) = &self.jetbrains {
            validate_nonempty_string(
                "simit project config: [jetbrains].plugin_dir",
                &jetbrains.plugin_dir,
            )?;
            validate_nonempty_string(
                "simit project config: [jetbrains].plugin_xml_id",
                &jetbrains.plugin_xml_id,
            )?;
            validate_nonempty_string(
                "simit project config: [jetbrains].package_installable",
                &jetbrains.package_installable,
            )?;
            validate_runner_label_opt("[jetbrains].runner", jetbrains.runner.as_deref())?;
            if let Some(cargo_package) = &jetbrains.cargo_package {
                validate_nonempty_string(
                    "simit project config: [jetbrains].cargo_package",
                    cargo_package,
                )?;
            }
            if let Some(channel) = &jetbrains.channel {
                validate_nonempty_string("simit project config: [jetbrains].channel", channel)?;
            }
            validate_github_environment_name(
                "simit project config: [jetbrains].environment",
                &jetbrains.environment,
            )?;
            validate_nonempty_string(
                "simit project config: [jetbrains].marketplace_token_file_env",
                &jetbrains.marketplace_token_file_env,
            )?;
            validate_nonempty_string(
                "simit project config: [jetbrains].certificate_chain_file_env",
                &jetbrains.certificate_chain_file_env,
            )?;
            validate_nonempty_string(
                "simit project config: [jetbrains].private_key_file_env",
                &jetbrains.private_key_file_env,
            )?;
            validate_nonempty_string(
                "simit project config: [jetbrains].private_key_password_file_env",
                &jetbrains.private_key_password_file_env,
            )?;
            validate_nonempty_string(
                "simit project config: [jetbrains].marketplace_token_secret",
                &jetbrains.marketplace_token_secret,
            )?;
            validate_nonempty_string(
                "simit project config: [jetbrains].certificate_chain_secret",
                &jetbrains.certificate_chain_secret,
            )?;
            validate_nonempty_string(
                "simit project config: [jetbrains].private_key_secret",
                &jetbrains.private_key_secret,
            )?;
            validate_nonempty_string(
                "simit project config: [jetbrains].private_key_password_secret",
                &jetbrains.private_key_password_secret,
            )?;
            validate_nonempty_strings(
                "simit project config: [jetbrains].prepublish_commands",
                &jetbrains.prepublish_commands,
            )?;
        }
        for (key, value) in &self.ci.extra_env {
            if key.trim().is_empty() {
                bail!("simit project config: [ci].extra_env keys must not be empty");
            }
            if key.contains('\n') || value.contains('\n') {
                bail!(
                    "simit project config: [ci].extra_env must not contain multiline keys or values"
                );
            }
        }
        Ok(())
    }

    pub fn write_ci(workspace_root: &Path, ci: &CiConfig) -> Result<bool> {
        let Some(file) = Self::render_ci(workspace_root, ci)? else {
            return Ok(false);
        };
        let path = workspace_root.join(&file.relative_path);
        std::fs::write(&path, file.content)
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(true)
    }

    /// The config file with `ci` persisted, or `None` when it is unchanged.
    /// A flake `simitConfig` source cannot be persisted and is an error.
    pub fn render_ci(
        workspace_root: &Path,
        ci: &CiConfig,
    ) -> Result<Option<crate::project::GeneratedFile>> {
        let sources = Self::load_sources(workspace_root)?;
        if sources.is_empty() && *ci == CiConfig::default() {
            return Ok(None);
        }
        let (filename, scope) = match sources.as_slice() {
            [] => ("simit.toml", None),
            [source] if source.label == "simit.toml" => ("simit.toml", None),
            [source] if source.label == "Cargo.toml [workspace.metadata.simit]" => {
                ("Cargo.toml", Some("workspace"))
            }
            [source] if source.label == "Cargo.toml [package.metadata.simit]" => {
                ("Cargo.toml", Some("package"))
            }
            [source] => {
                bail!(
                    "cannot persist [ci] into simit.toml while project config comes from {}; move project config into simit.toml first",
                    source.label
                );
            }
            _ => {
                let labels = sources
                    .iter()
                    .map(|source| source.label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!(
                    "multiple simit project config sources found ({labels}); keep exactly one of simit.toml, Cargo.toml [workspace.metadata.simit], Cargo.toml [package.metadata.simit], or flake outputs.simitConfig"
                );
            }
        };

        let unchanged = sources.len() == 1 && sources[0].config.ci == *ci;
        if unchanged && !ci.publish_crates {
            return Ok(None);
        }

        let path = workspace_root.join(filename);
        let current_text = if path.exists() {
            std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?
        } else {
            String::new()
        };
        let mut document = if current_text.trim().is_empty() {
            DocumentMut::new()
        } else {
            current_text
                .parse::<DocumentMut>()
                .with_context(|| format!("parsing {}", path.display()))?
        };
        let container = if let Some(scope) = scope {
            &mut document[scope]["metadata"]["simit"]
        } else {
            document.as_item_mut()
        };
        let container = container
            .as_table_like_mut()
            .context("project config must be a table")?;
        if unchanged {
            let table = container
                .get_mut("ci")
                .and_then(Item::as_table_like_mut)
                .context("[ci] must be a table")?;
            if table.contains_key("publish_strategy") {
                return Ok(None);
            }
            // Freeze the legacy policy without reformatting unrelated settings.
            table.insert("publish_strategy", value(ci.publish_strategy.as_str()));
        } else {
            let mut table = match container.remove("ci") {
                Some(Item::Table(table)) => table,
                Some(Item::Value(Value::InlineTable(table))) => table.into_table(),
                Some(_) => bail!("parsing {}: [ci] must be a table", path.display()),
                None => Table::new(),
            };
            table.set_implicit(false);
            set_ci_table(&mut table, ci)?;
            container.insert("ci", Item::Table(table));
        }

        let updated = document.to_string();
        if updated == current_text {
            return Ok(None);
        }
        Ok(Some(crate::project::GeneratedFile {
            relative_path: filename.into(),
            content: updated,
        }))
    }

    pub fn can_persist_ci(workspace_root: &Path) -> Result<bool> {
        let sources = Self::load_sources(workspace_root)?;
        match sources.as_slice() {
            [] => Ok(true),
            [source] if source.label == "simit.toml" => Ok(true),
            [source] if source.label.starts_with("Cargo.toml [") => Ok(true),
            [_] => Ok(false),
            _ => {
                let labels = sources
                    .iter()
                    .map(|source| source.label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!(
                    "multiple simit project config sources found ({labels}); keep exactly one of simit.toml, Cargo.toml [workspace.metadata.simit], Cargo.toml [package.metadata.simit], or flake outputs.simitConfig"
                );
            }
        }
    }

    pub(crate) fn ci_declaration(workspace_root: &Path) -> Result<Option<Item>> {
        Ok(Self::load_static_sources(workspace_root)?
            .into_iter()
            .next()
            .and_then(|source| source.ci))
    }

    /// Labels of the non-empty static config sources; never evaluates a flake.
    pub(crate) fn static_source_labels(workspace_root: &Path) -> Result<Vec<String>> {
        Ok(Self::load_static_sources(workspace_root)?
            .into_iter()
            .map(|source| source.label)
            .collect())
    }

    fn load_static_sources(workspace_root: &Path) -> Result<Vec<ProjectConfigSource>> {
        let mut sources = Vec::new();

        if let Some(source) = load_simit_toml(workspace_root)? {
            sources.push(source);
        }
        sources.extend(load_cargo_metadata_config(workspace_root)?);
        sources.retain(|source| !source.is_empty());
        Ok(sources)
    }

    fn load_sources(workspace_root: &Path) -> Result<Vec<ProjectConfigSource>> {
        let mut sources = Self::load_static_sources(workspace_root)?;
        if let Some(source) = load_flake_config(workspace_root)?.filter(|source| !source.is_empty())
        {
            sources.push(source);
        }

        Ok(sources)
    }

    /// Validate the optional `[homebrew]` section.
    ///
    /// Validation is intentionally lazy: `load` only parses the file, and
    /// callers that consume Homebrew settings decide when malformed Homebrew
    /// config should become fatal.
    pub fn validate_homebrew(&self) -> Result<()> {
        let Some(homebrew) = &self.homebrew else {
            return Ok(());
        };

        if homebrew.tap_url.is_empty() {
            bail!("simit project config: [homebrew].tap_url is required");
        }
        reject_basic_auth_url(
            "simit project config: [homebrew].tap_url",
            &homebrew.tap_url,
        )?;
        if homebrew.download_repo.is_empty() {
            bail!("simit project config: [homebrew].download_repo is required");
        }
        if let Some(desc) = &homebrew.description
            && desc.chars().count() > 80
        {
            bail!("simit project config: [homebrew].description must be 80 characters or fewer");
        }
        if let Some(home) = &homebrew.homepage
            && !home.starts_with("https://")
        {
            bail!("simit project config: [homebrew].homepage must start with https://");
        }
        if !homebrew.platforms.any_enabled() {
            bail!("simit project config: [homebrew].platforms has all platforms disabled");
        }

        Ok(())
    }

    /// Validate the optional `[chocolatey]` section.
    pub fn validate_chocolatey(&self) -> Result<()> {
        let Some(chocolatey) = &self.chocolatey else {
            return Ok(());
        };

        if chocolatey.download_repo.is_empty() {
            bail!("simit project config: [chocolatey].download_repo is required");
        }
        if let Some(desc) = &chocolatey.description
            && desc.chars().count() > 4000
        {
            bail!(
                "simit project config: [chocolatey].description must be 4000 characters or fewer"
            );
        }
        if let Some(tags) = &chocolatey.tags
            && tags.chars().count() > 4000
        {
            bail!("simit project config: [chocolatey].tags must be 4000 characters or fewer");
        }
        reject_basic_auth_url(
            "simit project config: [chocolatey].push.source",
            &chocolatey.push.source,
        )?;
        for dep in &chocolatey.dependencies {
            validate_dependency_id("simit project config: [chocolatey].dependencies", &dep.id)?;
            if let Some(version) = &dep.version {
                validate_nonempty_string(
                    "simit project config: [chocolatey].dependencies version",
                    version,
                )?;
            }
        }
        validate_chocolatey_shortcuts(&chocolatey.shortcuts, &chocolatey.gui_exes)?;

        Ok(())
    }

    /// Validate the optional `[scoop]` section.
    pub fn validate_scoop(&self) -> Result<()> {
        let Some(scoop) = &self.scoop else {
            return Ok(());
        };

        if scoop.bucket_url.is_empty() {
            bail!("simit project config: [scoop].bucket_url is required");
        }
        reject_basic_auth_url(
            "simit project config: [scoop].bucket_url",
            &scoop.bucket_url,
        )?;
        validate_secret_name(
            "simit project config: [scoop].bucket_token_secret",
            &scoop.bucket_token_secret,
        )?;
        if scoop.download_repo.is_empty() {
            bail!("simit project config: [scoop].download_repo is required");
        }
        if !scoop.architectures.any_enabled() {
            bail!("simit project config: [scoop].architectures has all architectures disabled");
        }

        Ok(())
    }

    /// Resolve Homebrew settings for one Cargo package.
    ///
    /// Workspaces may contain multiple packages; the caller is responsible for
    /// selecting the package whose metadata should provide fallbacks.
    pub fn resolve_homebrew(
        &self,
        overrides: HomebrewOverrides<'_>,
        package: &crate::cargo::Package,
    ) -> Result<ResolvedHomebrew> {
        self.validate_homebrew()?;

        let cfg = self.homebrew.as_ref();
        let name = merge(
            overrides.name.map(str::to_owned),
            cfg.and_then(|homebrew| homebrew.name.clone()),
            Some(package.name.clone()),
            "name",
        )?;
        let tap_url = merge(
            overrides.tap_url.map(str::to_owned),
            cfg.map(|homebrew| homebrew.tap_url.clone()),
            None,
            "tap_url",
        )?;
        reject_basic_auth_url("homebrew.tap_url", &tap_url)?;
        let description = merge(
            overrides.description.map(str::to_owned),
            cfg.and_then(|homebrew| homebrew.description.clone()),
            package.description.clone(),
            "description",
        )?;
        let homepage = merge(
            overrides.homepage.map(str::to_owned),
            cfg.and_then(|homebrew| homebrew.homepage.clone()),
            package.homepage.clone(),
            "homepage",
        )?;
        let license = merge(
            overrides.license.map(str::to_owned),
            cfg.and_then(|homebrew| homebrew.license.clone()),
            package.license.clone(),
            "license",
        )?;
        let download_repo = merge(
            overrides.download_repo.map(str::to_owned),
            cfg.map(|homebrew| homebrew.download_repo.clone()),
            None,
            "download_repo",
        )?;
        let archive_pattern = overrides
            .archive_pattern
            .map(str::to_owned)
            .or_else(|| cfg.map(|homebrew| homebrew.archive_pattern.clone()))
            .unwrap_or_else(default_archive_pattern);
        let binaries = resolve_binaries(overrides.binaries, cfg, &name);
        let mut platforms = cfg
            .map(|homebrew| homebrew.platforms.clone())
            .unwrap_or_default();
        apply_disabled_platforms(&mut platforms, overrides.disabled_platforms)?;

        if !platforms.any_enabled() {
            bail!("homebrew.platforms has all platforms disabled");
        }

        Ok(ResolvedHomebrew {
            tag_prefix: self.release.tag_prefix,
            name,
            binaries,
            tap_url,
            tap_token_secret: cfg.map_or_else(default_homebrew_tap_token_secret, |homebrew| {
                homebrew.tap_token_secret.clone()
            }),
            description,
            homepage,
            license,
            download_repo,
            archive_pattern,
            platforms,
        })
    }

    /// Resolve winget settings for one Cargo package. `license` and
    /// `short_description` stay optional so projects keep rendering;
    /// the release step reports them when they are missing.
    pub fn resolve_winget(&self, package: &crate::cargo::Package) -> Result<ResolvedWinget> {
        let cfg = self
            .winget
            .as_ref()
            .context("simit project config: [winget] is not configured")?;
        let (id_publisher, id_name) = cfg
            .package_id
            .split_once('.')
            .unwrap_or((&cfg.package_id, &cfg.package_id));
        let resolved = ResolvedWinget {
            package_id: cfg.package_id.clone(),
            download_repo: cfg.download_repo.clone(),
            zip_archive: cfg.zip_archive.clone(),
            arm64_zip_archive: cfg.arm64_zip_archive.clone(),
            token_secret: cfg.token_secret.clone(),
            publisher: cfg
                .publisher
                .clone()
                .unwrap_or_else(|| id_publisher.to_owned()),
            package_name: cfg
                .package_name
                .clone()
                .unwrap_or_else(|| id_name.to_owned()),
            license: cfg.license.clone().or_else(|| package.license.clone()),
            license_url: cfg.license_url.clone(),
            short_description: cfg.short_description.clone().or_else(|| {
                // A Cargo description winget would reject counts as unset, so
                // update-only projects keep rendering and the first submission
                // reports it.
                package
                    .description
                    .clone()
                    .filter(|d| winget_short_description_fits(d))
            }),
            homepage: cfg.homepage.clone().or_else(|| package.homepage.clone()),
            binary: cfg
                .binary
                .clone()
                .unwrap_or_else(|| format!("{}.exe", package.name)),
            command: cfg.command.clone().unwrap_or_else(|| package.name.clone()),
            dependencies: cfg.dependencies.clone(),
            files: cfg.files.clone(),
        };
        validate_winget_files(&resolved.files)?;
        for id in &resolved.dependencies {
            validate_dependency_id("simit project config: [winget].dependencies", id)?;
        }
        // The values are written into single-line YAML scalars by the release step.
        for (field, value) in [
            ("publisher", Some(&resolved.publisher)),
            ("package_name", Some(&resolved.package_name)),
            ("license", resolved.license.as_ref()),
            ("license_url", resolved.license_url.as_ref()),
            ("short_description", resolved.short_description.as_ref()),
            ("homepage", resolved.homepage.as_ref()),
            ("binary", Some(&resolved.binary)),
            ("command", Some(&resolved.command)),
        ] {
            if value.is_some_and(|value| value.contains(['\n', '\r'])) {
                bail!("simit project config: [winget].{field} must be a single line");
            }
        }
        if cfg
            .short_description
            .as_deref()
            .is_some_and(|d| !winget_short_description_fits(d))
        {
            bail!("simit project config: [winget].short_description must be 3-256 characters");
        }
        Ok(resolved)
    }

    /// Resolve Chocolatey settings for one Cargo package.
    pub fn resolve_chocolatey(
        &self,
        overrides: ChocolateyOverrides<'_>,
        package: &crate::cargo::Package,
    ) -> Result<ResolvedChocolatey> {
        let platform = crate::ci_resolution::release_backend(self, None, None)?.platform();
        self.resolve_chocolatey_for_platform(overrides, package, platform)
    }

    /// Like [`Self::resolve_chocolatey`], downloading archives from `platform`
    /// (the effective release platform, including a CLI override).
    pub fn resolve_chocolatey_for_platform(
        &self,
        overrides: ChocolateyOverrides<'_>,
        package: &crate::cargo::Package,
        platform: Platform,
    ) -> Result<ResolvedChocolatey> {
        self.validate_chocolatey()?;

        let cfg = self.chocolatey.as_ref();
        let name = merge_packager(
            overrides.name.map(str::to_owned),
            cfg.and_then(|chocolatey| chocolatey.name.clone()),
            Some(package.name.clone()),
            &missing_chocolatey_message("name"),
        )?;
        let id = overrides
            .id
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|chocolatey| chocolatey.id.clone()))
            .unwrap_or_else(|| name.clone());
        let title = overrides
            .title
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|chocolatey| chocolatey.title.clone()))
            .unwrap_or_else(|| name.clone());
        let authors = overrides
            .authors
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|chocolatey| chocolatey.authors.clone()));
        let authors =
            authors.or_else(|| (!package.authors.is_empty()).then(|| package.authors.join(", ")));
        let download_repo = merge_packager(
            overrides.download_repo.map(str::to_owned),
            cfg.map(|chocolatey| chocolatey.download_repo.clone()),
            None,
            &missing_chocolatey_message("download_repo"),
        )?;
        let description = merge_packager(
            overrides.description.map(str::to_owned),
            cfg.and_then(|chocolatey| chocolatey.description.clone()),
            package.description.clone(),
            &missing_chocolatey_message("description"),
        )?;
        if description.chars().count() > 4000 {
            bail!("chocolatey.description must be 4000 characters or fewer");
        }
        let summary = overrides
            .summary
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|chocolatey| chocolatey.summary.clone()));
        let project_url = merge_packager(
            overrides.project_url.map(str::to_owned),
            cfg.and_then(|chocolatey| chocolatey.project_url.clone()),
            package.homepage.clone(),
            &missing_chocolatey_message("project_url"),
        )?;
        let license_url = overrides
            .license_url
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|chocolatey| chocolatey.license_url.clone()));
        let icon_url = overrides
            .icon_url
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|chocolatey| chocolatey.icon_url.clone()));
        let package_source_url = overrides
            .package_source_url
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|chocolatey| chocolatey.package_source_url.clone()));
        let docs_url = overrides
            .docs_url
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|chocolatey| chocolatey.docs_url.clone()));
        let bug_tracker_url = overrides
            .bug_tracker_url
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|chocolatey| chocolatey.bug_tracker_url.clone()));
        let project_source_url = overrides
            .project_source_url
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|chocolatey| chocolatey.project_source_url.clone()));
        let tags = overrides
            .tags
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|chocolatey| chocolatey.tags.clone()));
        if let Some(tags) = &tags
            && tags.chars().count() > 4000
        {
            bail!("chocolatey.tags must be 4000 characters or fewer");
        }
        let release_notes_url = overrides
            .release_notes_url
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|chocolatey| chocolatey.release_notes_url.clone()));
        let archive_pattern = overrides
            .archive_pattern
            .map(str::to_owned)
            .or_else(|| cfg.map(|chocolatey| chocolatey.archive_pattern.clone()))
            .unwrap_or_else(default_windows_archive_pattern);
        let push_source = overrides
            .push_source
            .map(str::to_owned)
            .or_else(|| cfg.map(|chocolatey| chocolatey.push.source.clone()))
            .unwrap_or_else(default_chocolatey_push_source);
        reject_basic_auth_url("chocolatey.push.source", &push_source)?;

        Ok(ResolvedChocolatey {
            tag_prefix: self.release.tag_prefix,
            platform,
            name,
            id,
            title,
            authors,
            description,
            summary,
            project_url,
            license_url,
            icon_url,
            package_source_url,
            docs_url,
            bug_tracker_url,
            project_source_url,
            tags,
            release_notes_url,
            download_repo,
            archive_pattern,
            push: ChocolateyPushConfig {
                source: push_source,
            },
            nix_tool: cfg.map_or_else(default_chocolatey_nix_tool, |chocolatey| {
                chocolatey.nix_tool.clone()
            }),
            api_key_env: cfg.map_or_else(default_chocolatey_api_key_env, |chocolatey| {
                chocolatey.api_key_env.clone()
            }),
            api_key_secret: cfg.map_or_else(default_chocolatey_api_key_secret, |chocolatey| {
                chocolatey.api_key_secret.clone()
            }),
            api_key_from_runner: cfg.is_some_and(|chocolatey| chocolatey.api_key_from_runner),
            dependencies: cfg
                .map(|chocolatey| chocolatey.dependencies.clone())
                .unwrap_or_default(),
            shortcuts: cfg
                .map(|chocolatey| chocolatey.shortcuts.clone())
                .unwrap_or_default(),
            gui_exes: cfg
                .map(|chocolatey| chocolatey.gui_exes.clone())
                .unwrap_or_default(),
        })
    }

    /// Resolve Scoop settings for one Cargo package.
    pub fn resolve_scoop(
        &self,
        overrides: ScoopOverrides<'_>,
        package: &crate::cargo::Package,
    ) -> Result<ResolvedScoop> {
        self.validate_scoop()?;

        let cfg = self.scoop.as_ref();
        let name = merge_packager(
            overrides.name.map(str::to_owned),
            cfg.and_then(|scoop| scoop.name.clone()),
            Some(package.name.clone()),
            &missing_scoop_message("name"),
        )?;
        let bucket_url = merge_packager(
            overrides.bucket_url.map(str::to_owned),
            cfg.map(|scoop| scoop.bucket_url.clone()),
            None,
            &missing_scoop_message("bucket_url"),
        )?;
        reject_basic_auth_url("scoop.bucket_url", &bucket_url)?;
        let description = merge_packager(
            overrides.description.map(str::to_owned),
            cfg.and_then(|scoop| scoop.description.clone()),
            package.description.clone(),
            &missing_scoop_message("description"),
        )?;
        let homepage = merge_packager(
            overrides.homepage.map(str::to_owned),
            cfg.and_then(|scoop| scoop.homepage.clone()),
            package.homepage.clone(),
            &missing_scoop_message("homepage"),
        )?;
        let license = merge_packager(
            overrides.license.map(str::to_owned),
            cfg.and_then(|scoop| scoop.license.clone()),
            package.license.clone(),
            &missing_scoop_message("license"),
        )?;
        let download_repo = merge_packager(
            overrides.download_repo.map(str::to_owned),
            cfg.map(|scoop| scoop.download_repo.clone()),
            None,
            &missing_scoop_message("download_repo"),
        )?;
        let archive_pattern = overrides
            .archive_pattern
            .map(str::to_owned)
            .or_else(|| cfg.map(|scoop| scoop.archive_pattern.clone()))
            .unwrap_or_else(default_windows_archive_pattern);
        let binaries = resolve_scoop_binaries(overrides.binaries, cfg, &name);
        let mut architectures = cfg
            .map(|scoop| scoop.architectures.clone())
            .unwrap_or_default();
        apply_disabled_architectures(&mut architectures, overrides.disabled_architectures)?;

        if !architectures.any_enabled() {
            bail!("scoop.architectures has all architectures disabled");
        }

        let mut bucket_token_secret = cfg.map_or_else(default_scoop_bucket_token_secret, |scoop| {
            scoop.bucket_token_secret.clone()
        });
        // The historical Codeberg token cannot push to a GitHub bucket, and
        // the workflow's automatic GITHUB_TOKEN is scoped to the source repo.
        if bucket_token_secret.eq_ignore_ascii_case("CODEBERG_TOKEN")
            && url::Url::parse(&bucket_url).is_ok_and(|url| url.host_str() == Some("github.com"))
        {
            bucket_token_secret = default_scoop_bucket_token_secret();
        }
        Ok(ResolvedScoop {
            tag_prefix: self.release.tag_prefix,
            name,
            bucket_url,
            bucket_token_secret,
            description,
            homepage,
            license,
            download_repo,
            archive_pattern,
            binaries,
            architectures,
        })
    }

    /// Validate the optional `[aur]` section.
    pub fn validate_aur(&self) -> Result<()> {
        let Some(aur) = &self.aur else {
            return Ok(());
        };
        validate_owner_repo(
            "simit project config: [aur].download_repo",
            &aur.download_repo,
        )?;
        if !aur.flavors.any_enabled() {
            bail!("simit project config: [aur].flavors has all flavors disabled");
        }
        Ok(())
    }

    /// Validate the optional `[copr]` section.
    pub fn validate_copr(&self) -> Result<()> {
        let Some(copr) = &self.copr else {
            return Ok(());
        };
        validate_owner_repo(
            "simit project config: [copr].download_repo",
            &copr.download_repo,
        )?;
        for (name, path) in [
            ("makefile_path", &copr.makefile_path),
            ("srpm_dir", &copr.srpm_dir),
        ] {
            if path.is_empty()
                || path.contains(['\n', '\r', '\0'])
                || Path::new(path)
                    .components()
                    .any(|part| !matches!(part, std::path::Component::Normal(_)))
            {
                bail!(
                    "simit project config: [copr].{name} must be a non-empty workspace-relative path without traversal"
                );
            }
        }
        Ok(())
    }

    /// Validate the optional `[apt]` section.
    pub fn validate_apt(&self) -> Result<()> {
        let Some(apt) = &self.apt else {
            return Ok(());
        };
        if apt.repo_url.is_empty() {
            bail!("simit project config: [apt].repo_url is required");
        }
        // The apt repo_url is an SSH git remote (e.g. ssh://git@host/...), where a
        // `user@` userinfo is expected; only reject an embedded `:password@`.
        reject_password_url("simit project config: [apt].repo_url", &apt.repo_url)?;
        if let Some(public_url) = &apt.public_url
            && !public_url.starts_with("https://")
        {
            bail!("simit project config: [apt].public_url must start with https://");
        }
        if apt.pages.provider != "codeberg-git-pages" {
            bail!("simit project config: [apt].pages.provider must be codeberg-git-pages");
        }
        validate_runner_label_opt("[apt.pages].runner", apt.pages.runner.as_deref())?;
        Ok(())
    }

    /// Resolve AUR settings for one Cargo package.
    pub fn resolve_aur(
        &self,
        overrides: AurOverrides<'_>,
        package: &crate::cargo::Package,
    ) -> Result<ResolvedAur> {
        self.resolve_aur_with_host(overrides, package, "https://codeberg.org")
    }

    pub fn resolve_aur_for_platform(
        &self,
        overrides: AurOverrides<'_>,
        package: &crate::cargo::Package,
        platform: Platform,
    ) -> Result<ResolvedAur> {
        self.resolve_aur_with_host(overrides, package, platform.web_base_url())
    }

    fn resolve_aur_with_host(
        &self,
        overrides: AurOverrides<'_>,
        package: &crate::cargo::Package,
        host: &str,
    ) -> Result<ResolvedAur> {
        self.validate_aur()?;
        let cfg = self.aur.as_ref();
        let name = merge_packager(
            overrides.name.map(str::to_owned),
            cfg.and_then(|aur| aur.name.clone()),
            Some(package.name.clone()),
            &missing_packager_message("aur", "name", "--aur-name", "package.name"),
        )?;
        let description = merge_packager(
            overrides.description.map(str::to_owned),
            cfg.and_then(|aur| aur.description.clone()),
            package.description.clone(),
            &missing_packager_message(
                "aur",
                "description",
                "--aur-description",
                "package.description",
            ),
        )?;
        let license = merge_packager(
            overrides.license.map(str::to_owned),
            cfg.and_then(|aur| aur.license.clone()),
            package.license.clone(),
            &missing_packager_message("aur", "license", "--aur-license", "package.license"),
        )?;
        let download_repo = merge_packager(
            overrides.download_repo.map(str::to_owned),
            cfg.map(|aur| aur.download_repo.clone()),
            None,
            &missing_packager_message("aur", "download_repo", "--aur-download-repo", ""),
        )?;
        validate_owner_repo("aur.download_repo", &download_repo)?;
        let repo = repo_basename(&download_repo);
        let url = overrides
            .url
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|aur| aur.url.clone()))
            .unwrap_or_else(|| format!("{host}/{download_repo}"));
        let binaries = resolve_named_binaries(cfg.map(|aur| aur.binaries.as_slice()), &name);
        let git_url = cfg
            .and_then(|aur| aur.git_url.clone())
            .unwrap_or_else(|| format!("{host}/{download_repo}.git"));

        Ok(ResolvedAur {
            tag_prefix: self.release.tag_prefix,
            name,
            description,
            url,
            license,
            maintainer: cfg.and_then(|aur| aur.maintainer.clone()),
            maintainer_gpg: cfg.and_then(|aur| aur.maintainer_gpg.clone()),
            arch: cfg.map_or_else(default_aur_arch, |aur| aur.arch.clone()),
            depends: cfg.map(|aur| aur.depends.clone()).unwrap_or_default(),
            makedepends: cfg.map(|aur| aur.makedepends.clone()).unwrap_or_default(),
            bin_glibc_min: cfg.and_then(|aur| aur.bin_glibc_min.clone()),
            binaries,
            assets: cfg.map(|aur| aur.assets.clone()).unwrap_or_default(),
            license_file: cfg.map_or_else(default_aur_license_file, |aur| aur.license_file.clone()),
            readme: cfg.map_or_else(default_aur_readme, |aur| aur.readme.clone()),
            changelog: cfg.map_or_else(default_aur_doc_changelog, |aur| aur.changelog.clone()),
            download_repo,
            repo,
            source_archive_pattern: cfg.map_or_else(default_aur_source_archive_pattern, |aur| {
                aur.source_archive_pattern.clone()
            }),
            binary_archive_pattern: cfg.map_or_else(default_aur_binary_archive_pattern, |aur| {
                aur.binary_archive_pattern.clone()
            }),
            git_url,
            flavors: cfg.map(|aur| aur.flavors).unwrap_or_default(),
            ssh_remote: cfg.map_or_else(default_aur_ssh_remote, |aur| aur.ssh_remote.clone()),
            ssh_key_secret: cfg
                .map_or_else(default_aur_ssh_key_secret, |aur| aur.ssh_key_secret.clone()),
            stable_only: cfg.is_none_or(|aur| aur.stable_only),
        })
    }

    /// Resolve COPR settings for one Cargo package.
    pub fn resolve_copr(
        &self,
        overrides: CoprOverrides<'_>,
        package: &crate::cargo::Package,
    ) -> Result<ResolvedCopr> {
        self.resolve_copr_with_host(overrides, package, "https://codeberg.org")
    }

    pub fn resolve_copr_for_platform(
        &self,
        overrides: CoprOverrides<'_>,
        package: &crate::cargo::Package,
        platform: Platform,
    ) -> Result<ResolvedCopr> {
        self.resolve_copr_with_host(overrides, package, platform.web_base_url())
    }

    fn resolve_copr_with_host(
        &self,
        overrides: CoprOverrides<'_>,
        package: &crate::cargo::Package,
        host: &str,
    ) -> Result<ResolvedCopr> {
        self.validate_copr()?;
        let cfg = self.copr.as_ref();
        let name = merge_packager(
            overrides.name.map(str::to_owned),
            cfg.and_then(|copr| copr.name.clone()),
            Some(package.name.clone()),
            &missing_packager_message("copr", "name", "--copr-name", "package.name"),
        )?;
        let summary = merge_packager(
            overrides.summary.map(str::to_owned),
            cfg.and_then(|copr| copr.summary.clone()),
            package.description.clone(),
            &missing_packager_message("copr", "summary", "--copr-summary", "package.description"),
        )?;
        let description = overrides
            .description
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|copr| copr.description.clone()))
            .unwrap_or_else(|| summary.clone());
        let license = merge_packager(
            overrides.license.map(str::to_owned),
            cfg.and_then(|copr| copr.license.clone()),
            package.license.clone(),
            &missing_packager_message("copr", "license", "--copr-license", "package.license"),
        )?;
        let download_repo = merge_packager(
            overrides.download_repo.map(str::to_owned),
            cfg.map(|copr| copr.download_repo.clone()),
            None,
            &missing_packager_message("copr", "download_repo", "--copr-download-repo", ""),
        )?;
        validate_owner_repo("copr.download_repo", &download_repo)?;
        let repo = repo_basename(&download_repo);
        let url = overrides
            .url
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|copr| copr.url.clone()))
            .unwrap_or_else(|| format!("{host}/{download_repo}"));
        let binaries = resolve_named_binaries(cfg.map(|copr| copr.binaries.as_slice()), &name);
        let spec_path = cfg
            .and_then(|copr| copr.spec_path.clone())
            .unwrap_or_else(|| format!("{name}.spec"));
        let spec_components = Path::new(&spec_path).components();
        if spec_path.contains(['\n', '\r', '\0'])
            || !spec_components
                .clone()
                .any(|part| matches!(part, std::path::Component::Normal(_)))
            || spec_components.into_iter().any(|part| {
                !matches!(
                    part,
                    std::path::Component::Normal(_) | std::path::Component::CurDir
                )
            })
        {
            bail!(
                "simit project config: [copr].spec_path must be a non-empty workspace-relative path without traversal"
            );
        }
        let makefile_path = cfg.map_or_else(default_copr_makefile_path, |copr| {
            copr.makefile_path.clone()
        });
        let output_components = |path: &str| {
            Path::new(path)
                .components()
                .filter(|part| *part != std::path::Component::CurDir)
                .collect::<std::path::PathBuf>()
        };
        if output_components(&spec_path) == output_components(&makefile_path) {
            bail!("COPR spec_path and makefile_path must resolve to distinct output paths");
        }
        let project = overrides
            .project
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|copr| copr.project.clone()));
        let testing_project = cfg
            .and_then(|copr| copr.testing_project.clone())
            .or_else(|| {
                project
                    .as_deref()
                    .map(|project| format!("{project}-testing"))
            });

        Ok(ResolvedCopr {
            name,
            summary,
            description,
            license,
            url,
            download_repo,
            repo,
            build_requires: cfg
                .map(|copr| copr.build_requires.clone())
                .unwrap_or_default(),
            binaries,
            spec_path,
            makefile_path,
            srpm_dir: cfg.map_or_else(default_copr_srpm_dir, |copr| copr.srpm_dir.clone()),
            project,
            testing_project,
            login_secret: cfg
                .map_or_else(default_copr_login_secret, |copr| copr.login_secret.clone()),
            username_secret: cfg.map_or_else(default_copr_username_secret, |copr| {
                copr.username_secret.clone()
            }),
            token_secret: cfg
                .map_or_else(default_copr_token_secret, |copr| copr.token_secret.clone()),
            nix_tool: cfg.map_or_else(default_copr_nix_tool, |copr| copr.nix_tool.clone()),
        })
    }

    /// Resolve APT settings for one Cargo package.
    pub fn resolve_apt(
        &self,
        overrides: AptOverrides<'_>,
        package: &crate::cargo::Package,
    ) -> Result<ResolvedApt> {
        self.validate_apt()?;
        let cfg = self.apt.as_ref();
        let repo_url = merge_packager(
            overrides.repo_url.map(str::to_owned),
            cfg.map(|apt| apt.repo_url.clone()),
            None,
            &missing_packager_message("apt", "repo_url", "--apt-repo-url", ""),
        )?;
        reject_password_url("apt.repo_url", &repo_url)?;
        let label = overrides
            .label
            .map(str::to_owned)
            .or_else(|| cfg.and_then(|apt| apt.label.clone()))
            .unwrap_or_else(|| package.name.clone());
        let packages = cfg
            .map(|apt| apt.packages.clone())
            .filter(|packages| !packages.is_empty())
            .unwrap_or_else(|| vec![package.name.clone()]);

        Ok(ResolvedApt {
            label,
            repo_url,
            public_url: overrides
                .public_url
                .map(str::to_owned)
                .or_else(|| cfg.and_then(|apt| apt.public_url.clone())),
            pages_provider: cfg
                .map_or_else(default_apt_pages_provider, |apt| apt.pages.provider.clone()),
            pages_runner: cfg.and_then(|apt| apt.pages.runner.clone()),
            branch: cfg.map_or_else(default_apt_branch, |apt| apt.branch.clone()),
            distribution: cfg.map_or_else(default_apt_distribution, |apt| apt.distribution.clone()),
            architectures: cfg
                .map_or_else(default_apt_architectures, |apt| apt.architectures.clone()),
            components: cfg.map_or_else(default_apt_components, |apt| apt.components.clone()),
            debian_release: cfg
                .map_or_else(default_apt_debian_release, |apt| apt.debian_release.clone()),
            packages,
            build_deps: cfg.map(|apt| apt.build_deps.clone()).unwrap_or_default(),
            cargo_deb_version: cfg.map_or_else(default_cargo_deb_version, |apt| {
                apt.cargo_deb_version.clone()
            }),
            gpg_key_secret: cfg
                .map_or_else(default_apt_gpg_key_secret, |apt| apt.gpg_key_secret.clone()),
            gpg_key_id_secret: cfg.map_or_else(default_apt_gpg_key_id_secret, |apt| {
                apt.gpg_key_id_secret.clone()
            }),
            gpg_passphrase_secret: cfg.map_or_else(default_apt_gpg_passphrase_secret, |apt| {
                apt.gpg_passphrase_secret.clone()
            }),
            ssh_key_secret: cfg
                .map_or_else(default_apt_ssh_key_secret, |apt| apt.ssh_key_secret.clone()),
        })
    }

    /// Resolve the `[release.codeberg]` section, if present.
    pub fn resolve_codeberg_release(&self) -> Result<Option<ResolvedCodebergRelease>> {
        let Some(codeberg) = &self.release.codeberg else {
            return Ok(None);
        };
        validate_owner_repo(
            "simit project config: [release.codeberg].repo",
            &codeberg.repo,
        )?;
        Ok(Some(ResolvedCodebergRelease {
            repo: codeberg.repo.clone(),
            api_base: codeberg.api_base.clone(),
            token_secret: codeberg.token_secret.clone(),
            target_branch: codeberg.target_branch.clone(),
            body_from_changelog: codeberg.body_from_changelog,
        }))
    }

    /// Resolve the selected hosted release target, if configured.
    pub fn resolve_release_target(
        &self,
        platform: Platform,
    ) -> Result<Option<ResolvedReleaseTarget>> {
        if platform == Platform::Gitlab {
            return Ok(None);
        }
        let (provider, target) = match platform {
            Platform::Forgejo => (
                ReleaseProvider::Forgejo,
                self.release.codeberg.as_ref().map(|target| {
                    (
                        target.repo.clone(),
                        target.api_base.clone(),
                        target.token_secret.clone(),
                        target.target_branch.clone(),
                        target.body_from_changelog,
                    )
                }),
            ),
            Platform::Github => (
                ReleaseProvider::Github,
                self.release.github.as_ref().map(|target| {
                    (
                        target.repo.clone(),
                        target.api_base.clone(),
                        target.token_secret.clone(),
                        target.target_branch.clone(),
                        target.body_from_changelog,
                    )
                }),
            ),
            Platform::Gitlab => (ReleaseProvider::Github, None),
        };
        let Some((repo, api_base, token_secret, target_branch, body_from_changelog)) = target
        else {
            return Ok(None);
        };
        validate_owner_repo(
            match provider {
                ReleaseProvider::Forgejo => "simit project config: [release.codeberg].repo",
                ReleaseProvider::Github => "simit project config: [release.github].repo",
            },
            &repo,
        )?;
        Ok(Some(ResolvedReleaseTarget {
            provider,
            repo,
            api_base,
            token_secret,
            target_branch,
            body_from_changelog,
        }))
    }

    /// Resolve the `[ci.pages]` section, if present.
    pub fn resolve_codeberg_pages(&self) -> Result<Option<ResolvedCodebergPages>> {
        let Some(pages) = &self.ci.pages else {
            return Ok(None);
        };
        validate_owner_repo("simit project config: [ci.pages].repo", &pages.repo)?;
        let owner = pages
            .repo
            .split_once('/')
            .expect("validated owner/repo")
            .0
            .to_owned();
        Ok(Some(ResolvedCodebergPages {
            repo: pages.repo.clone(),
            owner,
            canonical_domain: pages.canonical_domain.clone(),
            site_output: pages.site_output.clone(),
            token_secret: pages.token_secret.clone(),
            source_branch: pages.source_branch.clone(),
            deploy_app: pages.deploy_app.clone(),
        }))
    }

    /// Resolve the `[vscode]` section, if present.
    pub fn resolve_vscode(&self) -> Result<Option<ResolvedVscode>> {
        let Some(vscode) = &self.vscode else {
            return Ok(None);
        };
        if let Some(codeberg_repo) = &vscode.codeberg_repo {
            validate_owner_repo(
                "simit project config: [vscode].codeberg_repo",
                codeberg_repo,
            )?;
        }
        let codeberg_owner = vscode
            .codeberg_repo
            .as_deref()
            .and_then(|repo| repo.split_once('/'))
            .map(|(owner, _)| owner.to_owned());
        Ok(Some(ResolvedVscode {
            extension_dir: vscode.extension_dir.clone(),
            runner: vscode.runner.clone(),
            codeberg_repo: vscode.codeberg_repo.clone(),
            codeberg_owner,
            codeberg_api_base: vscode.codeberg_api_base.clone(),
            codeberg_token_secret: vscode.codeberg_token_secret.clone(),
            pat_source: vscode.pat_source,
            vsce_pat_file_env: vscode.vsce_pat_file_env.clone(),
            ovsx_pat_file_env: vscode.ovsx_pat_file_env.clone(),
            vsce_pat_secret: vscode.vsce_pat_secret.clone(),
            ovsx_pat_secret: vscode.ovsx_pat_secret.clone(),
            environment: vscode.environment.clone(),
            package_command: vscode.package_command.clone(),
            cargo_package: vscode.cargo_package.clone(),
            prepublish_commands: vscode.prepublish_commands.clone(),
        }))
    }

    /// Resolve the `[jetbrains]` section, if present.
    pub fn resolve_jetbrains(&self) -> Result<Option<ResolvedJetbrains>> {
        let Some(jetbrains) = &self.jetbrains else {
            return Ok(None);
        };
        Ok(Some(ResolvedJetbrains {
            plugin_dir: jetbrains.plugin_dir.clone(),
            plugin_xml_id: jetbrains.plugin_xml_id.clone(),
            package_installable: jetbrains.package_installable.clone(),
            runner: jetbrains.runner.clone(),
            cargo_package: jetbrains.cargo_package.clone(),
            channel: jetbrains.channel.clone(),
            credential_source: jetbrains.credential_source,
            environment: jetbrains.environment.clone(),
            marketplace_token_file_env: jetbrains.marketplace_token_file_env.clone(),
            certificate_chain_file_env: jetbrains.certificate_chain_file_env.clone(),
            private_key_file_env: jetbrains.private_key_file_env.clone(),
            private_key_password_file_env: jetbrains.private_key_password_file_env.clone(),
            marketplace_token_secret: jetbrains.marketplace_token_secret.clone(),
            certificate_chain_secret: jetbrains.certificate_chain_secret.clone(),
            private_key_secret: jetbrains.private_key_secret.clone(),
            private_key_password_secret: jetbrains.private_key_password_secret.clone(),
            prepublish_commands: jetbrains.prepublish_commands.clone(),
        }))
    }

    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// Reject a `scheme://user:password@host/...` URL while permitting a bare
/// `scheme://user@host/...` userinfo, which SSH git remotes legitimately use.
fn reject_password_url(name: &str, value: &str) -> Result<()> {
    let Some(scheme_end) = value.find("://") else {
        return Ok(());
    };
    let authority_start = scheme_end + 3;
    let authority_end = value[authority_start..]
        .find(['/', '?', '#'])
        .map_or(value.len(), |offset| authority_start + offset);
    let authority = &value[authority_start..authority_end];
    if let Some((userinfo, _host)) = authority.rsplit_once('@')
        && userinfo.contains(':')
    {
        bail!("{name} must not include an embedded password");
    }
    Ok(())
}

fn validate_owner_repo(name: &str, value: &str) -> Result<()> {
    if value.split('/').count() != 2 || value.split('/').any(str::is_empty) {
        bail!("{name} must be OWNER/REPO");
    }
    Ok(())
}

fn repo_basename(download_repo: &str) -> String {
    download_repo
        .rsplit('/')
        .next()
        .unwrap_or(download_repo)
        .to_owned()
}

fn resolve_named_binaries(cfg: Option<&[String]>, name: &str) -> Vec<String> {
    cfg.filter(|binaries| !binaries.is_empty())
        .map_or_else(|| vec![name.to_owned()], <[String]>::to_vec)
}

fn missing_packager_message(
    channel: &str,
    field: &str,
    flag: &str,
    cargo_fallback: &str,
) -> String {
    let config_hint = config_hint();
    if cargo_fallback.is_empty() {
        format!(
            "{channel}.{field} not set: provide it via {flag} or {config_hint} [{channel}].{field}"
        )
    } else {
        format!(
            "{channel}.{field} not set: provide it via {flag}, {config_hint} [{channel}].{field}, or Cargo.toml {cargo_fallback}"
        )
    }
}

fn validate_nonempty_strings(name: &str, values: &[String]) -> Result<()> {
    if values.iter().any(|value| value.trim().is_empty()) {
        bail!("{name} must not contain empty values");
    }
    Ok(())
}

/// Package ids end up in single-token manifest fields: non-empty, no whitespace.
fn validate_dependency_id(name: &str, id: &str) -> Result<()> {
    if id.is_empty() || id.contains(char::is_whitespace) {
        bail!("{name} ids must be non-empty and contain no whitespace (got {id:?})");
    }
    Ok(())
}

/// A path inside an extracted archive: relative, no `..`, drive letter or
/// empty segment. Both separators count, because the consumer is Windows.
fn validate_archive_path(name: &str, path: &str) -> Result<()> {
    if path.is_empty()
        || path.contains(|c: char| c.is_control() || c == ':')
        || path.starts_with(['/', '\\'])
        || path
            .split(['/', '\\'])
            .any(|part| matches!(part, "" | "." | ".."))
    {
        bail!("{name} must be a relative path without `..`, `:` or empty segments (got {path:?})");
    }
    Ok(())
}

fn validate_winget_files(files: &[WingetFile]) -> Result<()> {
    let mut paths = std::collections::BTreeSet::new();
    let mut aliases = std::collections::BTreeSet::new();
    for file in files {
        validate_archive_path("simit project config: [[winget.files]] path", &file.path)?;
        if !paths.insert(file.path.as_str()) {
            bail!(
                "simit project config: [[winget.files]] path {:?} is listed twice",
                file.path
            );
        }
        let Some(alias) = &file.alias else { continue };
        // winget's PortableCommandAlias is 1-40 characters and must stay in the link directory.
        if alias.is_empty()
            || alias.chars().count() > 40
            || alias.contains(|c: char| c.is_control() || matches!(c, '/' | '\\' | ':'))
        {
            bail!(
                "simit project config: [[winget.files]] alias must be 1-40 characters without path separators (got {alias:?})"
            );
        }
        if !aliases.insert(alias.to_ascii_lowercase()) {
            bail!("simit project config: [[winget.files]] alias {alias:?} is not unique");
        }
    }
    Ok(())
}

fn validate_chocolatey_shortcuts(
    shortcuts: &[ChocolateyShortcut],
    gui_exes: &[String],
) -> Result<()> {
    const WHAT: &str = "simit project config: [chocolatey]";
    let mut names = std::collections::BTreeSet::new();
    for shortcut in shortcuts {
        let name = &shortcut.name;
        if name.trim().is_empty()
            || name.trim() != name
            || name.ends_with('.')
            || name.contains(|c: char| c.is_control() || "/\\:*?\"<>|".contains(c))
        {
            bail!(
                "{WHAT}.shortcuts name must be a file name without path separators or `:*?\"<>|` (got {name:?})"
            );
        }
        if !names.insert(name.to_lowercase()) {
            bail!("{WHAT}.shortcuts name {name:?} is not unique");
        }
        validate_archive_path(&format!("{WHAT}.shortcuts target"), &shortcut.target)?;
        if let Some(icon) = &shortcut.icon {
            validate_archive_path(&format!("{WHAT}.shortcuts icon"), icon)?;
        }
        if shortcut
            .arguments
            .as_deref()
            .is_some_and(|args| args.contains(|c: char| c.is_control()))
        {
            bail!("{WHAT}.shortcuts arguments must be a single line");
        }
    }
    let mut exes = std::collections::BTreeSet::new();
    for exe in gui_exes {
        validate_archive_path(&format!("{WHAT}.gui_exes"), exe)?;
        if !exe.to_ascii_lowercase().ends_with(".exe") || !exes.insert(exe.to_ascii_lowercase()) {
            bail!("{WHAT}.gui_exes entries must be unique paths ending in .exe (got {exe:?})");
        }
    }
    Ok(())
}

fn validate_nonempty_string(name: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        bail!("{name} must not be empty");
    }
    Ok(())
}

pub(crate) fn validate_environment_name(name: &str, value: &str) -> Result<()> {
    let mut bytes = value.bytes();
    if !bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        || !bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        bail!("{name} must be an environment variable identifier matching [A-Za-z_][A-Za-z0-9_]*");
    }
    Ok(())
}

fn validate_github_environment_name(name: &str, value: &str) -> Result<()> {
    validate_nonempty_string(name, value)?;
    if !value
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.'))
    {
        bail!("{name} must contain only ASCII letters, digits, '-', '_', and '.'");
    }
    Ok(())
}

fn validate_github_actions_secret_identifier(name: &str, value: &str) -> Result<()> {
    validate_secret_name(name, value)?;
    if value.to_ascii_uppercase().starts_with("GITHUB_") {
        bail!(
            "{name} must be a GitHub Actions secret identifier and not use the reserved GITHUB_ prefix"
        );
    }
    Ok(())
}

fn validate_secret_name(name: &str, value: &str) -> Result<()> {
    validate_nonempty_string(name, value)?;
    if value
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_digit())
        || !value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        bail!(
            "{name} must contain only ASCII letters, digits, and underscores and must not start with a digit"
        );
    }
    Ok(())
}

fn validate_runner_label_opt(name: &str, value: Option<&str>) -> Result<()> {
    if let Some(value) = value {
        validate_runner_label(value).map_err(|err| anyhow!("{name}: {err}"))?;
    }
    Ok(())
}

fn validate_required_gates(ci: &CiConfig) -> Result<()> {
    use std::collections::BTreeSet;
    let mut seen = BTreeSet::new();
    let mut artifact_names = BTreeSet::new();
    // Manual gates share the namespace so ids stay unique across workflows.
    for (manual, gate) in ci
        .required_gates
        .iter()
        .map(|gate| (false, gate))
        .chain(ci.manual_gates.iter().map(|gate| (true, gate)))
    {
        let id = gate.id.trim();
        if id.is_empty() {
            bail!("simit project config: [[ci.required_gates]] id must not be empty");
        }
        if !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            bail!(
                "simit project config: [[ci.required_gates]] id `{id}` must match [a-zA-Z0-9_-]+"
            );
        }
        if !seen.insert(id.to_owned()) {
            bail!("simit project config: [[ci.required_gates]] duplicate id `{id}`");
        }
        // Job names derive from the sanitized id (`gate-<sanitized>`), so
        // distinct raw ids that sanitize identically (`a_b` vs `a-b`) would
        // emit duplicate YAML keys and ambiguous `needs` references.
        let sanitized = crate::render::ci::sanitize_gate_id(id);
        if !seen.insert(format!("\0job:{sanitized}")) {
            bail!(
                "simit project config: [[ci.required_gates]] id `{id}` collides after sanitization (duplicate `gate-{sanitized}` job name)"
            );
        }
        if gate.run.trim().is_empty() || gate.run.contains(['\n', '\r']) {
            bail!(
                "simit project config: [[ci.required_gates.{id}]] run must be a non-empty single-line command"
            );
        }
        if gate.timeout_minutes == 0 || gate.timeout_minutes > 360 {
            bail!(
                "simit project config: [[ci.required_gates.{id}]] timeout_minutes must be 1..=360"
            );
        }
        if let Some(secret) = &gate.secret {
            if !manual {
                bail!("[[ci.required_gates]].secret is only supported on Crow manual gates");
            }
            validate_secret_name("[[ci.manual_gates]].secret", secret)?;
            if ci.required_secrets.contains(secret) || gate.env.contains_key(secret) {
                bail!(
                    "[[ci.manual_gates]].secret must not duplicate a required_secret or gate env key"
                );
            }
        }
        if let Some(artifacts) = &gate.artifacts {
            if gate.timeout_minutes > 345 {
                bail!(
                    "simit project config: required gate artifacts need 15 minutes of job overhead; timeout_minutes must be at most 345"
                );
            }
            // Each list renders its own workflow, so artifact names only
            // need to be unique within it.
            validate_gate_artifact_fields(
                artifacts,
                !artifact_names.insert((manual, &artifacts.name)),
            )?;
        }
        for (key, value) in &gate.env {
            if key.trim().is_empty() || key.contains(['\n', '\r', ' ', '=']) {
                bail!(
                    "simit project config: [[ci.required_gates.{id}]] env keys must be non-empty without whitespace or `=`"
                );
            }
            if value.contains(['\n', '\r']) {
                bail!(
                    "simit project config: [[ci.required_gates.{id}]] env value for `{key}` must be single-line"
                );
            }
        }
    }
    Ok(())
}

/// Shared by gates and target smokes; `name_taken` is the caller's uniqueness
/// verdict within the workflow that uploads the artifact.
fn validate_gate_artifact_fields(
    artifacts: &RequiredGateArtifacts,
    name_taken: bool,
) -> Result<()> {
    // @actions/core trims ECMAScript whitespace, including the BOM.
    if artifacts.name.trim().is_empty()
        || artifacts
            .name
            .trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}')
            != artifacts.name
        || artifacts.name.chars().any(char::is_control)
        || artifacts
            .name
            .contains(['/', '\\', ':', '"', '<', '>', '|', '*', '?'])
        || name_taken
    {
        bail!(
            "simit project config: required gate artifact names must be valid and unique without surrounding whitespace"
        );
    }
    if artifacts.paths.is_empty()
        || artifacts.paths.iter().any(|path| {
            path.trim().is_empty()
                || path.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}') != path
                || path.chars().any(char::is_control)
        })
    {
        bail!(
            "simit project config: required gate artifact paths must be non-empty single-line paths without surrounding whitespace"
        );
    }
    if !(1..=90).contains(&artifacts.retention_days) {
        bail!("simit project config: required gate artifact retention_days must be 1..=90");
    }
    validate_required_gate_artifact_expressions(artifacts)
}

fn validate_target_smokes(ci: &CiConfig) -> Result<()> {
    use std::collections::BTreeSet;
    let mut ids = BTreeSet::new();
    let mut jobs = BTreeSet::new();
    // The build job's own upload name is reserved in the same workflow.
    let mut artifact_names = BTreeSet::new();
    for smoke in &ci.target_smokes {
        let id = smoke.id.trim();
        let table = format!("[[ci.target_smokes]] `{id}`");
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            bail!("simit project config: [[ci.target_smokes]] id `{id}` must match [a-zA-Z0-9_-]+");
        }
        let sanitized = crate::render::ci::sanitize_gate_id(id);
        if !ids.insert(id.to_owned()) || !jobs.insert(sanitized.clone()) {
            bail!(
                "simit project config: [[ci.target_smokes]] id `{id}` is a duplicate (ids collide after sanitization to `{sanitized}`)"
            );
        }
        artifact_names.insert(format!("target-smoke-{sanitized}"));
        validate_runner_label(&smoke.runner)
            .map_err(|err| anyhow!("simit project config: {table} runner: {err}"))?;
        for (field, value) in [("nix_build", &smoke.nix_build), ("run", &smoke.run)] {
            if value.trim().is_empty() || value.contains(['\n', '\r']) {
                bail!("simit project config: {table} {field} must be a non-empty single line");
            }
        }
        // The build job runs with a fixed budget; the smoke job adds 15 minutes
        // of checkout/download/upload overhead to this limit.
        if smoke.timeout_minutes == 0 || smoke.timeout_minutes > 345 {
            bail!("simit project config: {table} timeout_minutes must be 1..=345");
        }
        for (key, value) in &smoke.env {
            if key.trim().is_empty()
                || key.contains(['\n', '\r', ' ', '='])
                || key == "SIMIT_TARGET_SMOKE_DIR"
            {
                bail!(
                    "simit project config: {table} env keys must be non-empty without whitespace or `=`, and cannot be SIMIT_TARGET_SMOKE_DIR"
                );
            }
            if value.contains(['\n', '\r']) {
                bail!("simit project config: {table} env value for `{key}` must be single-line");
            }
        }
    }
    for smoke in &ci.target_smokes {
        if let Some(artifacts) = &smoke.artifacts {
            validate_gate_artifact_fields(
                artifacts,
                !artifact_names.insert(artifacts.name.clone()),
            )?;
        }
    }
    Ok(())
}

fn validate_native_tests(ci: &CiConfig) -> Result<()> {
    let mut jobs = std::collections::BTreeSet::new();
    for test in &ci.native_tests {
        let id = test.id.trim();
        let table = format!("[[ci.native_tests]] `{id}`");
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            bail!("simit project config: [[ci.native_tests]] id `{id}` must match [a-zA-Z0-9_-]+");
        }
        let sanitized = crate::render::ci::sanitize_gate_id(id);
        if !jobs.insert(sanitized.clone()) {
            bail!(
                "simit project config: [[ci.native_tests]] id `{id}` is a duplicate (ids collide after sanitization to `{sanitized}`)"
            );
        }
        validate_runner_label(&test.runner)
            .map_err(|err| anyhow!("simit project config: {table} runner: {err}"))?;
        if test.args.contains(['\n', '\r']) {
            bail!("simit project config: {table} args must be a single line");
        }
        // The job adds 15 minutes of checkout and toolchain overhead (plus the
        // setup step's own limit) to this limit; GitHub caps a job at 360.
        let max_minutes = 345
            - if test.setup.is_some() {
                NATIVE_TEST_SETUP_MINUTES
            } else {
                0
            };
        if test.timeout_minutes == 0 || test.timeout_minutes > max_minutes {
            bail!("simit project config: {table} timeout_minutes must be 1..={max_minutes}");
        }
        if let Some(setup) = &test.setup
            && (setup.trim().is_empty() || setup.contains('\r'))
        {
            bail!(
                "simit project config: {table} setup must be non-empty shell commands without carriage returns"
            );
        }
        if let Some(toolchain) = &test.toolchain
            && !crate::render::ci::is_toolchain_name(toolchain)
        {
            bail!(
                "simit project config: {table} toolchain must be a rustup toolchain name such as stable, 1.85.0 or nightly-2026-01-01"
            );
        }
        for (key, value) in &test.env {
            if key.trim().is_empty() || key.contains(['\n', '\r', ' ', '=']) {
                bail!(
                    "simit project config: {table} env keys must be non-empty without whitespace or `=`"
                );
            }
            if value.contains(['\n', '\r']) {
                bail!("simit project config: {table} env value for `{key}` must be single-line");
            }
        }
    }
    Ok(())
}

fn set_native_tests_table(table: &mut Table, tests: &[NativeTest]) -> Result<()> {
    if tests.is_empty() {
        table.remove("native_tests");
        return Ok(());
    }
    let mut array = Array::new();
    for test in tests {
        let mut item = InlineTable::default();
        item.insert("id", Value::from(test.id.as_str()));
        item.insert("runner", Value::from(test.runner.as_str()));
        if test.args != default_native_test_args() {
            item.insert("args", Value::from(test.args.as_str()));
        }
        if test.timeout_minutes != default_native_test_timeout_minutes() {
            item.insert(
                "timeout_minutes",
                Value::from(i64::try_from(test.timeout_minutes)?),
            );
        }
        if let Some(toolchain) = &test.toolchain {
            item.insert("toolchain", Value::from(toolchain.as_str()));
        }
        if let Some(setup) = &test.setup {
            item.insert("setup", Value::from(setup.as_str()));
        }
        if !test.env.is_empty() {
            let mut env = InlineTable::default();
            for (key, value) in &test.env {
                env.insert(key.as_str(), Value::from(value.as_str()));
            }
            item.insert("env", Value::InlineTable(env));
        }
        array.push(Value::InlineTable(item));
    }
    table["native_tests"] = Item::Value(Value::Array(array));
    Ok(())
}

fn set_target_smokes_table(table: &mut Table, smokes: &[TargetSmoke]) -> Result<()> {
    if smokes.is_empty() {
        table.remove("target_smokes");
        return Ok(());
    }
    let mut array = Array::new();
    for smoke in smokes {
        let mut item = InlineTable::default();
        item.insert("id", Value::from(smoke.id.as_str()));
        item.insert("nix_build", Value::from(smoke.nix_build.as_str()));
        item.insert("runner", Value::from(smoke.runner.as_str()));
        item.insert("shell", Value::from(smoke.shell.as_str()));
        item.insert("run", Value::from(smoke.run.as_str()));
        if smoke.timeout_minutes != default_gate_timeout_minutes() {
            item.insert(
                "timeout_minutes",
                Value::from(i64::try_from(smoke.timeout_minutes)?),
            );
        }
        if !smoke.env.is_empty() {
            let mut env = InlineTable::default();
            for (key, value) in &smoke.env {
                env.insert(key.as_str(), Value::from(value.as_str()));
            }
            item.insert("env", Value::InlineTable(env));
        }
        if let Some(artifacts) = &smoke.artifacts {
            item.insert(
                "artifacts",
                Value::InlineTable(artifacts_inline_table(artifacts)?),
            );
        }
        array.push(Value::InlineTable(item));
    }
    table["target_smokes"] = Item::Value(Value::Array(array));
    Ok(())
}

fn artifacts_inline_table(artifacts: &RequiredGateArtifacts) -> Result<InlineTable> {
    let mut value = InlineTable::default();
    value.insert("name", Value::from(artifacts.name.as_str()));
    let mut paths = Array::new();
    for path in &artifacts.paths {
        paths.push(path.as_str());
    }
    value.insert("paths", Value::Array(paths));
    value.insert(
        "retention_days",
        Value::from(i64::try_from(artifacts.retention_days)?),
    );
    Ok(value)
}

fn validate_local_gate_steps(ci: &CiConfig) -> Result<()> {
    if !ci.local_gate_steps.is_empty() && !ci.local_gate {
        bail!("simit project config: [ci].local_gate_steps requires [ci].local_gate = true");
    }
    let mut seen = std::collections::BTreeSet::new();
    for step in &ci.local_gate_steps {
        let name = step.name.trim();
        if name.is_empty() || step.name.contains(['\n', '\r']) {
            bail!(
                "simit project config: [ci].local_gate_steps names must be non-empty single lines"
            );
        }
        if !seen.insert(name) {
            bail!("simit project config: [ci].local_gate_steps duplicate name `{name}`");
        }
        if step.run.trim().is_empty() {
            bail!("simit project config: [ci].local_gate_steps `{name}` run must not be empty");
        }
    }
    Ok(())
}

fn set_local_gate_steps(table: &mut Table, steps: &[LocalGateStep]) {
    if steps.is_empty() {
        table.remove("local_gate_steps");
        return;
    }
    let mut array = Array::new();
    for step in steps {
        let mut item = InlineTable::default();
        item.insert("name", Value::from(step.name.as_str()));
        item.insert("run", Value::from(step.run.as_str()));
        array.push(Value::InlineTable(item));
    }
    table["local_gate_steps"] = Item::Value(Value::Array(array));
}

fn set_required_gates_table(table: &mut Table, key: &str, gates: &[RequiredGate]) -> Result<()> {
    if gates.is_empty() {
        table.remove(key);
        return Ok(());
    }
    let mut array = Array::new();
    for gate in gates {
        let mut item = InlineTable::default();
        item.insert("id", Value::from(gate.id.as_str()));
        item.insert("run", Value::from(gate.run.as_str()));
        if let Some(secret) = &gate.secret {
            item.insert("secret", Value::from(secret.as_str()));
        }
        if let Some(runtime) = gate.runtime {
            item.insert("runtime", Value::from(runtime.as_str()));
        }
        if gate.timeout_minutes != default_gate_timeout_minutes() {
            item.insert(
                "timeout_minutes",
                Value::from(i64::try_from(gate.timeout_minutes)?),
            );
        }
        if !gate.env.is_empty() {
            let mut env = InlineTable::default();
            for (key, value) in &gate.env {
                env.insert(key.as_str(), Value::from(value.as_str()));
            }
            item.insert("env", Value::InlineTable(env));
        }
        if let Some(artifacts) = &gate.artifacts {
            item.insert(
                "artifacts",
                Value::InlineTable(artifacts_inline_table(artifacts)?),
            );
        }
        array.push(Value::InlineTable(item));
    }
    table[key] = Item::Value(Value::Array(array));
    Ok(())
}

fn validate_nix_system_runners(ci: &CiConfig) -> Result<()> {
    if ci.nix_system_runners.is_empty() {
        return Ok(());
    }

    if ci.platform != Some(Platform::Github) || ci.runtime != Some(Runtime::Nix) {
        bail!(
            "simit project config: [ci].nix_system_runners requires [ci].platform = \"github\" and [ci].runtime = \"nix\""
        );
    }
    if ci
        .provider
        .is_some_and(|provider| provider != CiProvider::Actions)
    {
        bail!("simit project config: [ci].nix_system_runners requires the Actions provider");
    }
    if ci.runner.is_some() {
        bail!("simit project config: [ci].runner cannot be combined with [ci].nix_system_runners");
    }

    validate_system_runner_map(
        "simit project config: [ci].nix_system_runners",
        &ci.nix_system_runners,
    )
}

fn validate_system_runner_map(name: &str, runners: &BTreeMap<String, String>) -> Result<()> {
    for (system, runner) in runners {
        if system.trim().is_empty()
            || !system
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            bail!("{name} has invalid Nix system `{system}`");
        }
        validate_runner_label(runner).map_err(|err| anyhow!("{name}.{system}: {err}"))?;
    }
    Ok(())
}

fn validate_nix_build_config(config: &ProjectConfig) -> Result<()> {
    let ci = &config.ci;
    let options = &ci.nix_build;
    if *options == NixBuildConfig::default() {
        return Ok(());
    }
    if ci.nix_builds.is_empty() {
        bail!("simit project config: [ci.nix_build] requires [ci].nix_builds");
    }
    if ci
        .platform
        .is_some_and(|platform| platform != Platform::Github)
        || ci
            .provider
            .is_some_and(|provider| provider != CiProvider::Actions)
    {
        bail!("simit project config: [ci.nix_build] requires GitHub Actions");
    }
    if options.only && (!ci.components.is_empty() || !ci.nix_system_runners.is_empty()) {
        bail!(
            "simit project config: [ci.nix_build].only cannot be combined with components or nix_system_runners"
        );
    }
    if options.only && ci.runtime == Some(Runtime::Cargo) {
        bail!("simit project config: [ci.nix_build].only requires the Nix runtime");
    }
    options.validate_push_tags()?;
    options.validate_runtime_inputs(ci.effective_k8s_consolidation())?;
    options.validate_system_runners(&ci.nix_builds)?;
    options.validate_groups(&ci.nix_builds)?;
    for (name, number, min, max) in [
        ("timeout_minutes", options.timeout_minutes, 1, 360),
        ("max_parallel", options.max_parallel, 1, 256),
        ("max_jobs", options.max_jobs, 1, 1024),
        ("cores", options.cores, 0, 1024),
        (
            "artifact_retention_days",
            options.artifact_retention_days,
            1,
            90,
        ),
    ] {
        if number.is_some_and(|number| !(min..=max).contains(&number)) {
            bail!("simit project config: [ci.nix_build].{name} must be {min}..={max}");
        }
    }
    if !options.capture_results
        && (!options.post_build.is_empty()
            || !options.post_build_always.is_empty()
            || options.artifact_retention_days.is_some())
    {
        bail!(
            "simit project config: [ci.nix_build].post_build, post_build_always and artifact_retention_days require capture_results"
        );
    }
    for (name, values) in [
        ("artifact_paths", &options.artifact_paths),
        ("extra_setup", &options.extra_setup),
        ("post_build", &options.post_build),
        ("post_build_always", &options.post_build_always),
    ] {
        validate_nonempty_strings(
            &format!("simit project config: [ci.nix_build].{name}"),
            values,
        )?;
    }
    if !options.capture_results && !options.artifact_paths.is_empty() {
        bail!("simit project config: [ci.nix_build].artifact_paths requires capture_results");
    }
    if options
        .artifact_paths
        .iter()
        .any(|path| path.contains(['\n', '\r']))
    {
        bail!("simit project config: [ci.nix_build].artifact_paths must be single-line paths");
    }
    for (name, value) in &options.extra_env {
        validate_github_actions_secret_identifier(
            "simit project config: [ci.nix_build].extra_env key",
            name,
        )?;
        if value.contains(['\n', '\r']) {
            bail!("simit project config: [ci.nix_build].extra_env values must be single-line");
        }
        if name == "SIMIT_NIX_BUILD_RESULTS" {
            bail!(
                "simit project config: [ci.nix_build].extra_env cannot override SIMIT_NIX_BUILD_RESULTS"
            );
        }
    }
    for name in &options.required_env {
        validate_github_actions_secret_identifier(
            "simit project config: [ci.nix_build].required_env",
            name,
        )?;
    }
    for name in &options.required_secrets {
        validate_github_actions_secret_identifier(
            "simit project config: [ci.nix_build].required_secrets",
            name,
        )?;
        let binding = format!("${{{{ secrets.{name} }}}}");
        if options.extra_env.get(name) != Some(&binding) {
            bail!(
                "simit project config: [ci.nix_build].required_secrets entry {name} requires extra_env.{name} = {binding:?}"
            );
        }
    }
    for (name, values) in [
        ("kvm_installables", &options.kvm_installables),
        ("oci_installables", &options.oci_installables),
    ] {
        validate_nonempty_strings(
            &format!("simit project config: [ci.nix_build].{name}"),
            values,
        )?;
        for member in values {
            if !ci.nix_builds.contains(member) {
                bail!(
                    "simit project config: [ci.nix_build].{name} entry {member:?} must be declared in [ci].nix_builds"
                );
            }
        }
    }
    if let Some(registry) = &options.oci_publish_registry {
        let trimmed = registry.trim();
        if trimmed.is_empty()
            || trimmed != registry
            || registry.contains(['\n', '\r', ' ', '\t'])
            || registry.contains("://")
            || registry.contains("${{")
        {
            bail!(
                "simit project config: [ci.nix_build].oci_publish_registry must be a bare registry/namespace prefix without scheme, whitespace, or Actions expressions"
            );
        }
    }
    Ok(())
}

fn validate_runner_profile(ci: &CiConfig) -> Result<()> {
    if ci.runner_profile.is_none() {
        if ci.k8s_consolidation.is_some() {
            bail!(
                "simit project config: [ci].k8s_consolidation requires [ci].runner_profile = \"canix-k8s-v1\""
            );
        }
        if ci.allow_public_k8s_pool {
            bail!(
                "simit project config: [ci].allow_public_k8s_pool requires [ci].runner_profile = \"canix-k8s-v1\""
            );
        }
        return Ok(());
    }

    if ci
        .platform
        .is_some_and(|platform| platform != Platform::Github)
        || ci
            .provider
            .is_some_and(|provider| provider != CiProvider::Actions)
        || ci.runtime.is_some_and(|runtime| runtime != Runtime::Nix)
    {
        bail!(
            "simit project config: [ci].runner_profile = \"canix-k8s-v1\" requires GitHub Actions with runtime = \"nix\""
        );
    }
    crate::render::ci::k8s_profile::validate_manual_runner_overrides(
        ci.runner.as_deref(),
        &ci.nix_system_runners,
        &ci.nix_build.system_runners,
    )?;
    let is_forbidden_k8s_qual_secret = |name: &str| {
        let upper = name.to_ascii_uppercase();
        upper.starts_with("ATTIC_") || upper.starts_with("GARAGE_")
    };
    for secret in ci
        .required_secrets
        .iter()
        .chain(&ci.nix_build.required_secrets)
    {
        if is_forbidden_k8s_qual_secret(secret) {
            bail!(
                "simit project config: [ci].runner_profile = \"canix-k8s-v1\" cannot expose Attic or Garage write token `{secret}` in qualification workflows"
            );
        }
    }
    let text_fields = ci
        .extra_env
        .values()
        .chain(ci.nix_build.extra_env.values())
        .chain(ci.extra_setup.iter())
        .chain(ci.nix_build.extra_setup.iter())
        .chain(ci.nix_build.post_build.iter())
        .chain(ci.nix_build.post_build_always.iter())
        .chain(ci.check_command.iter())
        .chain(
            ci.required_gates
                .iter()
                .flat_map(|gate| gate.env.values().chain(std::iter::once(&gate.run))),
        );
    for text in text_fields {
        let refs = crate::render::ci::k8s_profile::extract_secret_references(text)?;
        for secret in refs {
            if is_forbidden_k8s_qual_secret(&secret) {
                bail!(
                    "simit project config: [ci].runner_profile = \"canix-k8s-v1\" cannot expose Attic or Garage write token `{secret}` in qualification workflows"
                );
            }
        }
    }
    Ok(())
}

fn set_nix_build_table(table: &mut Table, options: &NixBuildConfig) -> Result<()> {
    if *options == NixBuildConfig::default() {
        table.remove("nix_build");
        return Ok(());
    }
    let mut build = Table::new();
    build.set_implicit(false);
    set_bool(&mut build, "only", options.only);
    set_bool(&mut build, "separate_events", options.separate_events);
    set_string_array(&mut build, "push_branches", &options.push_branches);
    set_string_array(&mut build, "push_tags", &options.push_tags);
    set_string_map(&mut build, "system_runners", &options.system_runners);
    set_string_array(&mut build, "check_systems", &options.check_systems);
    set_string_array(
        &mut build,
        "dependency_installables",
        &options.dependency_installables,
    );
    set_string_array(
        &mut build,
        "fresh_installables",
        &options.fresh_installables,
    );
    set_string_array(
        &mut build,
        "cache_installables",
        &options.cache_installables,
    );
    set_optional_string(
        &mut build,
        "engine_revision",
        options.engine_revision.as_deref(),
    );
    if !options.groups.is_empty() {
        let mut groups = Table::new();
        for (name, members) in &options.groups {
            set_string_array(&mut groups, name, members);
        }
        build["groups"] = Item::Table(groups);
    }
    set_bool(&mut build, "kvm", options.kvm);
    set_string_array(&mut build, "kvm_installables", &options.kvm_installables);
    set_string_array(&mut build, "oci_installables", &options.oci_installables);
    set_optional_string(
        &mut build,
        "oci_publish_registry",
        options.oci_publish_registry.as_deref(),
    );
    set_bool(&mut build, "capture_results", options.capture_results);
    for (name, number) in [
        ("timeout_minutes", options.timeout_minutes),
        ("max_parallel", options.max_parallel),
        ("dependency_max_mib", options.dependency_max_mib),
        ("max_jobs", options.max_jobs),
        ("cores", options.cores),
        ("artifact_retention_days", options.artifact_retention_days),
    ] {
        if let Some(number) = number {
            build[name] = value(i64::try_from(number).with_context(|| {
                format!("[ci.nix_build].{name} exceeds the TOML integer range")
            })?);
        }
    }
    set_string_array(&mut build, "artifact_paths", &options.artifact_paths);
    set_string_array(&mut build, "extra_setup", &options.extra_setup);
    set_string_array(&mut build, "post_build", &options.post_build);
    set_string_array(&mut build, "post_build_always", &options.post_build_always);
    set_string_map(&mut build, "extra_env", &options.extra_env);
    set_string_array(&mut build, "required_secrets", &options.required_secrets);
    set_string_array(&mut build, "required_env", &options.required_env);
    table["nix_build"] = Item::Table(build);
    Ok(())
}

fn set_ci_table(table: &mut Table, ci: &CiConfig) -> Result<()> {
    if let Some(config) = &ci.custody {
        let mut custody = Table::new();
        if config.protocol == custody::Protocol::SealedV2 {
            custody["protocol"] = value("sealed-v2");
        }
        custody["repository"] = value(&config.repository);
        custody["status_context"] = value(&config.status_context);
        custody["producer_attempt"] = value(
            i64::try_from(config.producer_attempt)
                .context("[ci.custody].producer_attempt exceeds the TOML integer range")?,
        );
        let mut producers = Table::new();
        for (name, producer) in &config.producers {
            let mut entry = Table::new();
            entry["workflow"] = value(&producer.workflow);
            set_string_array(&mut entry, "jobs", &producer.jobs);
            set_string_array(&mut entry, "artifacts", &producer.artifacts);
            producers[name] = Item::Table(entry);
        }
        custody["producers"] = Item::Table(producers);
        table["custody"] = Item::Table(custody);
    } else {
        table.remove("custody");
    }
    if let Some(cache) = &ci.cache {
        let mut cache_table = Table::new();
        // Explicit empty cache tables disable inherited release cache settings.
        for (name, values) in [
            ("substituters", &cache.substituters),
            ("trusted_public_keys", &cache.trusted_public_keys),
        ] {
            let mut array = Array::new();
            for value in values {
                array.push(value.as_str());
            }
            cache_table[name] = Item::Value(Value::Array(array));
        }
        table["cache"] = Item::Table(cache_table);
    } else {
        table.remove("cache");
    }
    set_optional_string(table, "provider", ci.provider.map(ci_provider_name));
    set_optional_string(table, "platform", ci.platform.map(Platform::as_str));
    set_optional_string(table, "runtime", ci.runtime.map(runtime_name));
    set_optional_string(
        table,
        "nix_setup_action_ref",
        ci.nix_setup_action_ref
            .as_ref()
            .map(NixSetupActionRef::as_str),
    );
    set_optional_string(table, "runner", ci.runner.as_deref());
    set_string_map(table, "nix_system_runners", &ci.nix_system_runners);
    set_optional_string(table, "windows_runner", ci.windows_runner.as_deref());
    set_optional_string(
        table,
        "runner_profile",
        ci.runner_profile.map(RunnerProfile::as_str),
    );
    set_optional_string(
        table,
        "k8s_consolidation",
        ci.k8s_consolidation.map(K8sConsolidation::as_str),
    );
    set_bool(table, "allow_public_k8s_pool", ci.allow_public_k8s_pool);
    set_optional_string(table, "qualified_by", ci.qualified_by.as_deref());
    set_bool(table, "workspace", ci.workspace);
    set_optional_string(table, "check_command", ci.check_command.as_deref());
    if ci.independent_lanes
        && let Some(enabled) = ci.nix_flake_check
    {
        table["nix_flake_check"] = value(enabled);
    } else {
        set_optional_bool_default_true(table, "nix_flake_check", ci.nix_flake_check);
    }
    set_bool(table, "independent_lanes", ci.independent_lanes);
    set_bool(table, "single_pass", ci.single_pass);
    set_bool(table, "separate_events", ci.separate_events);
    set_string_array(table, "push_branches", &ci.push_branches);
    set_optional_string(
        table,
        "workspace_strategy",
        (ci.workspace_strategy != WorkspaceStrategy::Members).then_some(
            match ci.workspace_strategy {
                WorkspaceStrategy::Members => "members",
                WorkspaceStrategy::Aggregate => "aggregate",
            },
        ),
    );
    set_string_array(table, "packages", &ci.packages);
    set_string_array(table, "exclude_packages", &ci.exclude_packages);
    table.remove("package_features");
    if !ci.package_features.is_empty() {
        let mut features = Table::new();
        for (package, names) in &ci.package_features {
            let array: Array = names.iter().map(String::as_str).collect();
            features[package] = value(array);
        }
        table["package_features"] = Item::Table(features);
    }
    if let Some(all_targets) = ci.clippy_all_targets {
        table["clippy_all_targets"] = value(all_targets);
    } else {
        table.remove("clippy_all_targets");
    }
    set_bool(table, "format_all_rust_files", ci.format_all_rust_files);
    set_string_array(table, "format_excludes", &ci.format_excludes);
    set_string_array(table, "nix_builds", &ci.nix_builds);
    set_nix_build_table(table, &ci.nix_build)?;
    match ci.all_features {
        Some(false) => table["all_features"] = value(false),
        Some(true) | None => {
            table.remove("all_features");
        }
    }
    set_bool(table, "unit_tests_only", ci.unit_tests_only);
    set_bool(table, "with_nextest", ci.with_nextest);
    set_bool(table, "with_nix_cargo_cache", ci.with_nix_cargo_cache);
    set_bool(table, "with_msrv", ci.with_msrv);
    set_bool(table, "with_audit", ci.with_audit);
    set_bool(table, "with_deny", ci.with_deny);
    set_bool(table, "with_docs", ci.with_docs);
    set_bool(table, "local_gate", ci.local_gate);
    set_local_gate_steps(table, &ci.local_gate_steps);
    set_bool(table, "with_artifacts", ci.with_artifacts);
    set_bool(table, "with_pypi_publish", ci.with_pypi_publish);
    set_optional_string(table, "pypi_token_secret", ci.pypi_token_secret.as_deref());
    set_bool(table, "pypi_trusted_publishing", ci.pypi_trusted_publishing);
    set_bool(table, "publish_crates", ci.publish_crates);
    if ci.publish_crates
        || ci.publish_strategy != PublishStrategy::Members
        || table.contains_key("publish_strategy")
    {
        table["publish_strategy"] = value(ci.publish_strategy.as_str());
    } else {
        table.remove("publish_strategy");
    }
    set_required_gates_table(table, "required_gates", &ci.required_gates)?;
    set_required_gates_table(table, "manual_gates", &ci.manual_gates)?;
    set_target_smokes_table(table, &ci.target_smokes)?;
    set_native_tests_table(table, &ci.native_tests)?;
    set_string_array(table, "extra_setup", &ci.extra_setup);
    set_string_map(table, "extra_env", &ci.extra_env);
    set_string_map(table, "workflow_templates", &ci.workflow_templates);
    set_string_map(table, "workflow_variables", &ci.workflow_variables);
    set_string_map(table, "step_runners", &ci.step_runners);
    set_string_array(table, "required_secrets", &ci.required_secrets);
    set_string_array(table, "required_env", &ci.required_env);
    set_bool(table, "om_ci", ci.om_ci);
    set_bool(table, "om_ci_augment", ci.om_ci_augment);
    set_optional_string(table, "omnix_ref", ci.omnix_ref.as_deref());
    set_optional_pages_table(table, ci.pages.as_ref());
    set_crow_table(table, &ci.crow);
    Ok(())
}

fn set_crow_table(table: &mut Table, crow: &CrowCiConfig) {
    if *crow == CrowCiConfig::default() {
        table.remove("crow");
        return;
    }
    let mut crow_table = Table::new();
    crow_table.set_implicit(false);
    if crow.format != CrowWorkflowFormat::Yaml {
        crow_table["format"] = value(match crow.format {
            CrowWorkflowFormat::Yaml => "yaml",
            CrowWorkflowFormat::Jsonnet => "jsonnet",
        });
    }
    if let Some(image) = &crow.image {
        crow_table["image"] = value(image.as_str());
    }
    if let Some(nix_image) = &crow.nix_image {
        crow_table["nix_image"] = value(nix_image.as_str());
    }
    set_optional_string(
        &mut crow_table,
        "check_command",
        crow.check_command.as_deref(),
    );
    set_optional_string(
        &mut crow_table,
        "check_push_secret",
        crow.check_push_secret.as_deref(),
    );
    set_optional_string(
        &mut crow_table,
        "check_secret",
        crow.check_secret.as_deref(),
    );
    if let Some(platform) = &crow.platform {
        crow_table["platform"] = value(platform.as_str());
    }
    if !crow.labels.is_empty() {
        set_string_map(&mut crow_table, "labels", &crow.labels);
    }
    if let Some(workspace_base) = &crow.workspace_base {
        crow_table["workspace_base"] = value(workspace_base.as_str());
    }
    set_bool(&mut crow_table, "skip_clone", crow.skip_clone);
    set_bool(&mut crow_table, "combine_steps", crow.combine_steps);
    set_optional_string(&mut crow_table, "cargo_home", crow.cargo_home.as_deref());
    set_bool(&mut crow_table, "shallow_clone", crow.shallow_clone);
    set_string_array(&mut crow_table, "paths_include", &crow.paths_include);
    set_string_array(&mut crow_table, "paths_exclude", &crow.paths_exclude);
    set_bool(&mut crow_table, "strip_ci_debug", crow.strip_ci_debug);
    if let Some(jobs) = crow.build_jobs {
        crow_table["build_jobs"] = value(i64::from(jobs));
    }
    if let Some(cache) = &crow.sccache {
        let mut item = Table::new();
        item.set_implicit(false);
        set_bool(&mut item, "enabled", cache.enabled);
        set_string_map(&mut item, "env", &cache.env);
        set_optional_string(&mut item, "secret", cache.secret.as_deref());
        crow_table["sccache"] = Item::Table(item);
    }
    if !crow.variables.is_empty() {
        let mut variables = Table::new();
        variables.set_implicit(false);
        for (name, variable) in &crow.variables {
            let mut item = Table::new();
            item.set_implicit(false);
            set_optional_string(&mut item, "description", variable.description.as_deref());
            set_string_array(&mut item, "options", &variable.options);
            set_optional_string(&mut item, "default", variable.default.as_deref());
            set_bool(&mut item, "required", variable.required);
            variables[name] = Item::Table(item);
        }
        crow_table["variables"] = Item::Table(variables);
    }
    table["crow"] = Item::Table(crow_table);
}

fn ci_provider_name(provider: CiProvider) -> &'static str {
    match provider {
        CiProvider::Actions => "actions",
        CiProvider::Crow => "crow",
    }
}

fn set_optional_pages_table(table: &mut Table, pages: Option<&CodebergPagesConfig>) {
    let Some(pages) = pages else {
        table.remove("pages");
        return;
    };

    let mut pages_table = Table::new();
    pages_table.set_implicit(false);
    pages_table["repo"] = value(pages.repo.as_str());
    if let Some(canonical_domain) = &pages.canonical_domain {
        pages_table["canonical_domain"] = value(canonical_domain.as_str());
    }
    if pages.site_output != default_pages_site_output() {
        pages_table["site_output"] = value(pages.site_output.as_str());
    }
    if pages.token_secret != default_codeberg_token_secret() {
        pages_table["token_secret"] = value(pages.token_secret.as_str());
    }
    if pages.source_branch != default_pages_source_branch() {
        pages_table["source_branch"] = value(pages.source_branch.as_str());
    }
    if pages.deploy_app != default_pages_deploy_app() {
        pages_table["deploy_app"] = value(pages.deploy_app.as_str());
    }
    table["pages"] = Item::Table(pages_table);
}

fn set_optional_string(table: &mut Table, key: &str, value_text: Option<&str>) {
    match value_text {
        Some(value_text) => table[key] = value(value_text),
        None => {
            table.remove(key);
        }
    }
}

fn set_bool(table: &mut Table, key: &str, enabled: bool) {
    if enabled {
        table[key] = value(enabled);
    } else {
        table.remove(key);
    }
}

fn set_optional_bool_default_true(table: &mut Table, key: &str, enabled: Option<bool>) {
    match enabled {
        Some(false) => table[key] = value(false),
        Some(true) | None => {
            table.remove(key);
        }
    }
}

fn set_string_array(table: &mut Table, key: &str, values: &[String]) {
    if values.is_empty() {
        table.remove(key);
        return;
    }
    let mut array = Array::new();
    for value_text in values {
        array.push(value_text.as_str());
    }
    table[key] = Item::Value(Value::Array(array));
}

fn set_string_map(table: &mut Table, key: &str, values: &BTreeMap<String, String>) {
    if values.is_empty() {
        table.remove(key);
        return;
    }
    // Replacing a `[ci.<key>]` table in place keeps its header key decor,
    // which renders `key= {...}`; a fresh key gets normal formatting.
    if table.get(key).is_some_and(Item::is_table) {
        table.remove(key);
    }
    let mut inline = InlineTable::default();
    for (map_key, map_value) in values {
        inline.insert(map_key, Value::from(map_value.as_str()));
    }
    table[key] = Item::Value(Value::InlineTable(inline));
}

fn runtime_name(runtime: Runtime) -> &'static str {
    match runtime {
        Runtime::Cargo => "cargo",
        Runtime::Nix => "nix",
    }
}

#[derive(Debug)]
struct ProjectConfigSource {
    label: String,
    config: ProjectConfig,
    ci: Option<Item>,
}

impl ProjectConfigSource {
    fn is_empty(&self) -> bool {
        self.config.is_empty()
            && self
                .ci
                .as_ref()
                .and_then(Item::as_table_like)
                .is_none_or(toml_edit::TableLike::is_empty)
    }
}

#[derive(Debug, Default, Deserialize)]
struct CargoManifestConfig {
    #[serde(default)]
    package: Option<CargoPackageConfig>,
    #[serde(default)]
    workspace: Option<CargoWorkspaceConfig>,
}

#[derive(Debug, Default, Deserialize)]
struct CargoPackageConfig {
    #[serde(default)]
    metadata: CargoMetadataConfig,
}

#[derive(Debug, Default, Deserialize)]
struct CargoWorkspaceConfig {
    #[serde(default)]
    metadata: CargoMetadataConfig,
}

#[derive(Debug, Default, Deserialize)]
struct CargoMetadataConfig {
    #[serde(default)]
    simit: Option<ProjectConfig>,
}

fn load_simit_toml(workspace_root: &Path) -> Result<Option<ProjectConfigSource>> {
    let path = workspace_root.join("simit.toml");
    if !path.exists() {
        return Ok(None);
    }

    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let config =
        toml_edit::de::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let document = text.parse::<DocumentMut>()?;
    Ok(Some(ProjectConfigSource {
        label: "simit.toml".to_owned(),
        config,
        ci: document.get("ci").cloned(),
    }))
}

fn load_cargo_metadata_config(workspace_root: &Path) -> Result<Vec<ProjectConfigSource>> {
    let path = workspace_root.join("Cargo.toml");
    if !path.exists() {
        return Ok(Vec::new());
    }

    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let manifest: CargoManifestConfig =
        toml_edit::de::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let document = text.parse::<DocumentMut>()?;
    let ci = |scope| {
        document
            .get(scope)
            .and_then(|item| item.get("metadata"))
            .and_then(|item| item.get("simit"))
            .and_then(|item| item.get("ci"))
            .cloned()
    };

    let mut sources = Vec::new();
    if let Some(config) = manifest
        .workspace
        .and_then(|workspace| workspace.metadata.simit)
    {
        sources.push(ProjectConfigSource {
            label: "Cargo.toml [workspace.metadata.simit]".to_owned(),
            config,
            ci: ci("workspace"),
        });
    }
    if let Some(config) = manifest.package.and_then(|package| package.metadata.simit) {
        sources.push(ProjectConfigSource {
            label: "Cargo.toml [package.metadata.simit]".to_owned(),
            config,
            ci: ci("package"),
        });
    }

    Ok(sources)
}

static NO_FLAKE_EVAL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Refuse to evaluate flake `simitConfig` sources for the rest of this
/// process. Child simit processes opt out with `SIMIT_NO_FLAKE_EVAL=1`.
pub(crate) fn disable_flake_eval() {
    NO_FLAKE_EVAL.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn load_flake_config(workspace_root: &Path) -> Result<Option<ProjectConfigSource>> {
    let path = workspace_root.join("flake.nix");
    if !path.exists() || !flake_declares_simit_config(&path)? {
        return Ok(None);
    }
    if NO_FLAKE_EVAL.load(std::sync::atomic::Ordering::Relaxed)
        || std::env::var_os("SIMIT_NO_FLAKE_EVAL").is_some_and(|value| value == "1")
    {
        bail!("flake outputs.simitConfig was not evaluated (flake evaluation is disabled)");
    }

    let command_text = "nix --extra-experimental-features 'nix-command flakes' eval --json --no-update-lock-file --no-write-lock-file --option accept-flake-config false --option allow-import-from-derivation false .#simitConfig";
    let output = Command::new("nix")
        .current_dir(workspace_root)
        .args([
            "--extra-experimental-features",
            "nix-command flakes",
            "eval",
            "--json",
            "--no-update-lock-file",
            "--no-write-lock-file",
            "--option",
            "accept-flake-config",
            "false",
            "--option",
            "allow-import-from-derivation",
            "false",
            ".#simitConfig",
        ])
        .output()
        .with_context(|| {
            format!(
                "running `{command_text}` to read flake outputs.simitConfig; ensure Nix is installed and flakes are enabled"
            )
        })?;

    if !output.status.success() {
        bail!(
            "flake outputs.simitConfig could not be evaluated; fix the flake and rerun `{command_text}` to validate it:\n{}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let declaration: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("parsing flake outputs.simitConfig JSON")?;
    let config: ProjectConfig = serde_json::from_value(declaration.clone())
        .context("parsing flake outputs.simitConfig JSON")?;
    let ci = declaration
        .get("ci")
        .and_then(serde_json::Value::as_object)
        .map(|ci| {
            // Only declaration presence is needed here. Flake JSON can contain
            // null Option values, which are valid config but not valid TOML.
            let mut table = Table::new();
            for key in ci.keys() {
                table.insert(key, value(true));
            }
            Item::Table(table)
        });
    if config.monorepo.as_ref().is_some_and(|monorepo| {
        monorepo
            .components
            .iter()
            .any(|component| !component.releases.is_empty())
    }) {
        bail!(
            "native release owners require static simit.toml or Cargo metadata policy; flake outputs.simitConfig cannot preserve non-evaluated historical publication policy"
        );
    }
    Ok(Some(ProjectConfigSource {
        label: "flake outputs.simitConfig".to_owned(),
        config,
        ci,
    }))
}

pub(crate) fn flake_declares_simit_config(path: &Path) -> Result<bool> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(text
        .lines()
        .map(str::trim_start)
        .any(|line| !line.starts_with('#') && line.contains("simitConfig") && line.contains('=')))
}

fn reject_basic_auth_url(name: &str, value: &str) -> Result<()> {
    let Some(scheme_end) = value.find("://") else {
        return Ok(());
    };
    let authority_start = scheme_end + 3;
    let authority_end = value[authority_start..]
        .find(['/', '?', '#'])
        .map_or(value.len(), |offset| authority_start + offset);
    if value[authority_start..authority_end].contains('@') {
        bail!("{name} must not include embedded credentials");
    }
    Ok(())
}

fn resolve_binaries(
    cli: Option<&[String]>,
    cfg: Option<&HomebrewConfig>,
    name: &str,
) -> Vec<String> {
    cli.filter(|values| !values.is_empty())
        .map(<[String]>::to_vec)
        .or_else(|| {
            cfg.and_then(|homebrew| {
                (!homebrew.binaries.is_empty()).then(|| homebrew.binaries.clone())
            })
        })
        .unwrap_or_else(|| vec![name.to_owned()])
}

fn resolve_scoop_binaries(
    cli: Option<&[String]>,
    cfg: Option<&ScoopConfig>,
    name: &str,
) -> Vec<String> {
    cli.filter(|values| !values.is_empty())
        .map(<[String]>::to_vec)
        .or_else(|| scoop_config_binaries(cfg))
        .unwrap_or_else(|| vec![name.to_owned()])
}

fn scoop_config_binaries(cfg: Option<&ScoopConfig>) -> Option<Vec<String>> {
    cfg.and_then(|scoop| (!scoop.binaries.is_empty()).then(|| scoop.binaries.clone()))
}

fn apply_disabled_platforms(
    platforms: &mut HomebrewPlatformsConfig,
    disabled: &[String],
) -> Result<()> {
    for key in disabled {
        match key.as_str() {
            "darwin_arm" => platforms.darwin_arm = false,
            "darwin_intel" => platforms.darwin_intel = false,
            "linux_arm" => platforms.linux_arm = false,
            "linux_intel" => platforms.linux_intel = false,
            _ => bail!(
                "homebrew disabled platform must be one of darwin_arm, darwin_intel, linux_arm, linux_intel"
            ),
        }
    }

    Ok(())
}

fn apply_disabled_architectures(
    architectures: &mut ScoopArchSet,
    disabled: &[String],
) -> Result<()> {
    for key in disabled {
        match key.as_str() {
            "x64" => architectures.x64 = false,
            "arm64" => architectures.arm64 = false,
            _ => bail!("scoop disabled architecture must be one of x64, arm64"),
        }
    }

    Ok(())
}

fn merge<T>(cli: Option<T>, cfg: Option<T>, metadata: Option<T>, name: &str) -> Result<T> {
    cli.or(cfg)
        .or(metadata)
        .ok_or_else(|| anyhow!("{}", missing_message(name)))
}

fn merge_packager<T>(
    cli: Option<T>,
    cfg: Option<T>,
    metadata: Option<T>,
    missing: &str,
) -> Result<T> {
    cli.or(cfg).or(metadata).ok_or_else(|| anyhow!("{missing}"))
}

fn missing_message(name: &str) -> String {
    let config_hint = config_hint();
    match name {
        "name" => {
            format!(
                "homebrew.name not set: provide it via --homebrew-name, {config_hint} [homebrew].name, or Cargo.toml package.name"
            )
        }
        "tap_url" => {
            format!(
                "homebrew.tap_url not set: provide it via --homebrew-tap or {config_hint} [homebrew].tap_url"
            )
        }
        "description" => {
            format!(
                "homebrew.description not set: provide it via --homebrew-description, {config_hint} [homebrew].description, or Cargo.toml package.description"
            )
        }
        "homepage" => {
            format!(
                "homebrew.homepage not set: provide it via --homebrew-homepage, {config_hint} [homebrew].homepage, or Cargo.toml package.homepage"
            )
        }
        "license" => {
            format!(
                "homebrew.license not set: provide it via --homebrew-license, {config_hint} [homebrew].license, or Cargo.toml package.license"
            )
        }
        "download_repo" => {
            format!(
                "homebrew.download_repo not set: provide it via --homebrew-download-repo or {config_hint} [homebrew].download_repo"
            )
        }
        _ => "homebrew setting not set".to_owned(),
    }
}

fn missing_chocolatey_message(name: &str) -> String {
    let config_hint = config_hint();
    match name {
        "name" => {
            format!(
                "chocolatey.name not set: provide it via --choco-name, {config_hint} [chocolatey].name, or Cargo.toml package.name"
            )
        }
        "description" => {
            format!(
                "chocolatey.description not set: provide it via --choco-description, {config_hint} [chocolatey].description, or Cargo.toml package.description"
            )
        }
        "project_url" => {
            format!(
                "chocolatey.project_url not set: provide it via --choco-project-url, {config_hint} [chocolatey].project_url, or Cargo.toml package.homepage"
            )
        }
        "download_repo" => {
            format!(
                "chocolatey.download_repo not set: provide it via --choco-download-repo or {config_hint} [chocolatey].download_repo"
            )
        }
        _ => "chocolatey setting not set".to_owned(),
    }
}

fn missing_scoop_message(name: &str) -> String {
    let config_hint = config_hint();
    match name {
        "name" => {
            format!(
                "scoop.name not set: provide it via --scoop-name, {config_hint} [scoop].name, or Cargo.toml package.name"
            )
        }
        "bucket_url" => {
            format!(
                "scoop.bucket_url not set: provide it via --scoop-bucket or {config_hint} [scoop].bucket_url"
            )
        }
        "description" => {
            format!(
                "scoop.description not set: provide it via --scoop-description, {config_hint} [scoop].description, or Cargo.toml package.description"
            )
        }
        "homepage" => {
            format!(
                "scoop.homepage not set: provide it via --scoop-homepage, {config_hint} [scoop].homepage, or Cargo.toml package.homepage"
            )
        }
        "license" => {
            format!(
                "scoop.license not set: provide it via --scoop-license, {config_hint} [scoop].license, or Cargo.toml package.license"
            )
        }
        "download_repo" => {
            format!(
                "scoop.download_repo not set: provide it via --scoop-download-repo or {config_hint} [scoop].download_repo"
            )
        }
        _ => "scoop setting not set".to_owned(),
    }
}

fn config_hint() -> &'static str {
    "simit.toml, Cargo.toml [workspace.metadata.simit]/[package.metadata.simit], or flake outputs.simitConfig"
}

#[cfg(test)]
mod extract_tests {
    use super::*;

    #[test]
    fn ci_config_rejects_integers_outside_toml_range() {
        let ci = CiConfig {
            nix_build: NixBuildConfig {
                max_jobs: Some(u64::MAX),
                ..NixBuildConfig::default()
            },
            ..CiConfig::default()
        };
        let mut table = Table::new();
        let error = set_ci_table(&mut table, &ci).unwrap_err();
        assert!(error.to_string().contains("[ci.nix_build].max_jobs"));
        assert!(!table.contains_key("nix_build"));
    }

    fn entry(archive: &str, member: &str, asset: &str) -> ExtractAssetConfig {
        ExtractAssetConfig {
            archive: archive.to_owned(),
            member: member.to_owned(),
            asset: asset.to_owned(),
        }
    }

    fn check(entries: Vec<ExtractAssetConfig>) -> Result<()> {
        ArtifactsConfig {
            extract: entries,
            ..ArtifactsConfig::default()
        }
        .validate_extract()
    }

    #[test]
    fn parses_and_accepts_the_sorrel_entry() {
        let artifacts: ArtifactsConfig = toml_edit::de::from_str(
            r#"
[[extract]]
archive = "sorrel-{version}-x86_64-windows.zip"
member = "sorrel.exe"
asset = "sorrel-{version}-x86_64-windows.exe"
"#,
        )
        .unwrap();
        assert_eq!(artifacts.extract.len(), 1);
        artifacts.validate_extract().unwrap();
        check(vec![entry("a-{version}.tar.gz", "bin/a", "a-{version}")]).unwrap();
        check(vec![entry("a.tgz", "a", "a")]).unwrap();
        assert!(
            toml_edit::de::from_str::<ArtifactsConfig>(
                "[[extract]]\narchive='a.zip'\nmember='a'\nasset='b'\nextra=1"
            )
            .is_err()
        );
        assert_eq!(ArtifactsConfig::default().extract.len(), 0);
    }

    #[test]
    fn rejects_invalid_entries() {
        let ok = || entry("a.zip", "a.exe", "a.exe.copy");
        let bad: Vec<(&str, Vec<ExtractAssetConfig>)> = vec![
            ("asset slash", vec![entry("a.zip", "a", "dir/a")]),
            ("asset dotdot", vec![entry("a.zip", "a", "..")]),
            ("asset empty", vec![entry("a.zip", "a", "")]),
            ("archive slash", vec![entry("d/a.zip", "a", "b")]),
            ("member absolute", vec![entry("a.zip", "/a", "b")]),
            ("member dotdot", vec![entry("a.zip", "x/../a", "b")]),
            ("member empty", vec![entry("a.zip", "", "b")]),
            ("member glob", vec![entry("a.zip", "*.exe", "b")]),
            ("unknown ext", vec![entry("a.7z", "a", "b")]),
            ("unknown placeholder", vec![entry("a-{ver}.zip", "a", "b")]),
            ("shell metachar", vec![entry("a.zip", "a", "b$(x)")]),
            (
                "integrity name",
                vec![entry("a.zip", "a", "SHA256SUMS.txt")],
            ),
            (
                "duplicate asset",
                vec![ok(), entry("b.zip", "b", "a.exe.copy")],
            ),
            (
                "asset equals archive",
                vec![entry("a.zip", "a", "b.zip"), entry("b.zip", "b", "c")],
            ),
        ];
        for (why, entries) in bad {
            let err = check(entries).expect_err(why).to_string();
            assert!(
                err.contains("[[release.artifacts.extract]]"),
                "{why}: {err}"
            );
        }
        check(vec![ok()]).unwrap();
    }
}

#[cfg(test)]
mod windows_signing_tests {
    use super::*;

    fn parse(toml: &str) -> Result<WindowsSigningConfig> {
        let config: WindowsSigningConfig = toml_edit::de::from_str(toml)?;
        config.validate()?;
        Ok(config)
    }

    const SIGNPATH: &str = "provider='signpath'\norganization_id='0000-1'\nproject_slug='sorrel'\nsigning_policy_slug='release-signing'\narchives=['sorrel-{version}-x86_64-windows.zip']\npe_files=['sorrel.exe','sorrelw.exe']\n";
    const OSSL: &str = "binaries=['a']\nsign_name='a'\nsign_url='https://a'\ntar_archive='a-{version}.tar.gz'\nzip_archive='a-{version}.zip'\n";

    #[test]
    fn accepts_both_providers_and_defaults_to_osslsigncode() {
        let ossl = parse(OSSL).unwrap();
        assert_eq!(ossl.provider, WindowsSigningProvider::Osslsigncode);
        assert_eq!(ossl.pfx_secret(), "WINDOWS_SIGNING_PFX");
        assert_eq!(ossl.dir(), "release/windows-x86_64");
        let signpath = parse(SIGNPATH).unwrap();
        assert!(signpath.is_signpath());
        assert_eq!(signpath.api_token_secret(), "SIGNPATH_API_TOKEN");
        assert_eq!(signpath.wait_timeout_seconds(), 3600);
    }

    #[test]
    fn rejects_mixed_missing_and_unsafe_fields() {
        let cases = [
            (format!("{SIGNPATH}sign_name='x'\n"), "belongs to provider"),
            (format!("{SIGNPATH}pfx_secret='X'\n"), "belongs to provider"),
            (format!("{OSSL}project_slug='x'\n"), "belongs to provider"),
            (format!("{OSSL}archives=['a.zip']\n"), "belongs to provider"),
            ("binaries=['a']\n".to_owned(), "sign_name is required"),
            (
                "provider='signpath'\n".to_owned(),
                "organization_id is required",
            ),
            (
                SIGNPATH.replace("pe_files=['sorrel.exe','sorrelw.exe']", "pe_files=[]"),
                "at least one entry",
            ),
            (
                SIGNPATH.replace("sorrel-{version}-x86_64-windows.zip", "a.tar.gz"),
                "ending in .zip",
            ),
            (
                SIGNPATH.replace("sorrel-{version}-x86_64-windows.zip", "x/a.zip"),
                "bare file name",
            ),
            (SIGNPATH.replace("sorrel.exe'", "../x.exe'"), "without `..`"),
            (SIGNPATH.replace("sorrel.exe'", "a$(b).exe'"), "pe_files"),
            (
                SIGNPATH.replace("release-signing", "a b"),
                "signing_policy_slug",
            ),
            (
                format!("{SIGNPATH}api_token_secret='GITHUB_X'\n"),
                "GITHUB_",
            ),
            (
                format!("{SIGNPATH}wait_timeout_seconds=5\n"),
                "between 60 and 21600",
            ),
        ];
        for (toml, expected) in cases {
            let err = parse(&toml).expect_err(&toml).to_string();
            assert!(err.contains(expected), "{toml}: {err}");
        }
        assert!(parse(&format!("{SIGNPATH}typo=1\n")).is_err());
    }
}

#[cfg(test)]
mod release_bundle_tests {
    use super::*;

    #[test]
    fn minisign_public_key_rejects_actions_expressions() {
        let config: ProjectConfig = toml_edit::de::from_str(
            r#"[release.artifacts]
minisign_pub = "keys/${{ github.ref_name }}.pub"
"#,
        )
        .unwrap();
        let err = config.validate_common().unwrap_err().to_string();
        assert!(err.contains("[release.artifacts].minisign_pub"), "{err}");
    }

    fn parse(toml: &str) -> Result<ArtifactsConfig> {
        let artifacts: ArtifactsConfig = toml_edit::de::from_str(toml)?;
        artifacts.validate_cargo()?;
        artifacts.validate_release_bundles()?;
        Ok(artifacts)
    }

    #[test]
    fn native_cargo_release_rejects_unsafe_or_ambiguous_jobs() {
        let job = r#"
[[cargo]]
id = "linux-amd64"
runner = "ubuntu-24.04"
target = "x86_64-unknown-linux-gnu"
toolchain = "1.95.0"
binaries = ["demo"]
archive = "demo-{version}.tar.gz"
prefix = "demo-{version}"
"#;
        assert_eq!(parse(job).unwrap().effective_nix_bundle_attrs().len(), 0);
        for (old, new, field) in [
            ("linux-amd64", "linux.amd64", ": id"),
            ("ubuntu-24.04", "${{ evil }}", ": runner"),
            (
                "x86_64-unknown-linux-gnu",
                "aarch64-linux-android",
                ": target",
            ),
            ("1.95.0", "stable", ": toolchain"),
            ("1.95.0", "nightly-2026-02-31", ": toolchain"),
            ("[\"demo\"]", "[]", ": binaries"),
            ("[\"demo\"]", "[\"demo\", \"DEMO\"]", ": binaries"),
            ("demo-{version}.tar.gz", "../demo.tar.gz", ": archive"),
            ("demo-{version}.tar.gz", "demo-{tag}.zip", ": archive"),
            ("demo-{version}.tar.gz", "demo-{version}.deb", ": archive"),
            (
                "prefix = \"demo-{version}\"",
                "prefix = \"bad/$name\"",
                ": prefix",
            ),
        ] {
            let err = parse(&job.replace(old, new)).unwrap_err().to_string();
            assert!(err.contains(field), "{err}");
        }
        assert!(
            parse(&format!("{job}{job}"))
                .unwrap_err()
                .to_string()
                .contains(": id")
        );
        assert!(
            parse(&format!("{job}{}", job.replace("linux-amd64", "other")))
                .unwrap_err()
                .to_string()
                .contains(": archive")
        );
    }

    #[test]
    fn accepts_a_native_runner_matrix_with_bundle_outputs() {
        let artifacts = parse(
            "prebuild_binaries = true\nbinstall = true\n\n[system_runners]\nx86_64-linux = \"ubuntu-24.04\"\naarch64-darwin = \"macos-15\"\n",
        )
        .unwrap();
        assert_eq!(artifacts.system_runners["aarch64-darwin"], "macos-15");
        assert!(artifacts.binstall);
        assert!(parse("nix_bundle_attrs = [\"cli-bundle\"]\n\n[system_runners]\nx86_64-linux = \"ubuntu-latest\"\n").is_ok());
        assert!(parse("").is_ok());
    }

    #[test]
    fn rejects_unknown_systems_empty_labels_and_missing_bundles() {
        for (toml, expected) in [
            (
                "prebuild_binaries = true\n\n[system_runners]\nriscv64-linux = \"ubuntu-24.04\"\n",
                "unsupported Nix system",
            ),
            (
                "prebuild_binaries = true\n\n[system_runners]\nx86_64-linux = \"\"\n",
                "runner",
            ),
            (
                "[system_runners]\nx86_64-linux = \"ubuntu-24.04\"\n",
                "require prebuild_binaries or nix_bundle_attrs",
            ),
            ("binstall = true\n", "require prebuild_binaries"),
        ] {
            let err = parse(toml).unwrap_err().to_string();
            assert!(err.contains(expected), "{toml}: {err}");
        }
        assert!(parse("prebuild_binaries = true\n\n[system_runners]\nx86_64-linux = \"ubuntu-24.04\"\nextra = \"x\"\n").is_err());
    }

    #[test]
    fn expands_platforms_to_native_runners() {
        let artifacts =
            parse("prebuild_binaries = true\nplatforms = [\"linux\", \"macos\", \"windows\"]\n")
                .unwrap();
        assert_eq!(
            artifacts.effective_system_runners(),
            BTreeMap::from([
                ("aarch64-darwin".to_owned(), "macos-15".to_owned()),
                ("x86_64-linux".to_owned(), "ubuntu-24.04".to_owned()),
            ])
        );
        // `macos` is complete on its own; `windows` adds no runner.
        assert!(parse("prebuild_binaries = true\nplatforms = [\"macos\"]\n").is_ok());
        // An explicit runner wins for the same system.
        let artifacts = parse(
            "prebuild_binaries = true\nplatforms = [\"linux\"]\n\n[system_runners]\nx86_64-linux = \"ubuntu-latest\"\n",
        )
        .unwrap();
        assert_eq!(
            artifacts.effective_system_runners()["x86_64-linux"],
            "ubuntu-latest"
        );
        // `platforms` alone selects the conventional bundle output.
        let artifacts = parse("platforms = [\"linux\", \"macos\"]\n").unwrap();
        assert_eq!(
            artifacts.effective_nix_bundle_attrs(),
            ["release-bundle".to_owned()]
        );
        // An explicit bundle list still wins.
        let artifacts =
            parse("platforms = [\"linux\"]\nnix_bundle_attrs = [\"desktop-bundle\"]\n").unwrap();
        assert_eq!(
            artifacts.effective_nix_bundle_attrs(),
            ["desktop-bundle".to_owned()]
        );
    }

    #[test]
    fn platform_archives_match_their_rust_targets() {
        assert!(ReleasePlatform::Linux.serves_target("x86_64-unknown-linux-musl"));
        assert!(ReleasePlatform::Linux.serves_target("aarch64-unknown-linux-gnu"));
        assert!(!ReleasePlatform::Linux.serves_target("x86_64-pc-windows-gnu"));
        assert!(ReleasePlatform::Macos.serves_target("aarch64-apple-darwin"));
        assert!(!ReleasePlatform::Macos.serves_target("x86_64-unknown-linux-gnu"));
        assert!(ReleasePlatform::Windows.serves_target("x86_64-pc-windows-gnu"));
        assert!(ReleasePlatform::Windows.serves_target("aarch64-pc-windows-msvc"));
        assert!(!ReleasePlatform::Windows.serves_target("aarch64-apple-darwin"));
    }

    #[test]
    fn rejects_unknown_platforms_and_windows_without_linux() {
        for (toml, expected) in [
            (
                "prebuild_binaries = true\nplatforms = [\"haiku\"]\n",
                "unknown variant",
            ),
            (
                "prebuild_binaries = true\nplatforms = [\"windows\"]\n",
                "without `linux`",
            ),
        ] {
            let err = parse(toml).unwrap_err().to_string();
            assert!(err.contains(expected), "{toml}: {err}");
        }
    }
}
