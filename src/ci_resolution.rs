//! Shared CI option resolution for generation and drift detection.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::cli::{CiProvider, Platform, Runtime, RuntimeChoice, WorkspaceStrategy};
use crate::config::{CiConfig, ProjectConfig};
use crate::pages_infer::shell_unquote;
use crate::render::ci::{CiOptions, OMNIX_REF_DEFAULT, OmCiMode};

/// A validated CI target: the concrete backend simit will render for a chosen
/// (provider, platform) pair.
///
/// This is the capability matrix. Constructing a [`CiBackend`] validates the
/// pair up front instead of silently generating a workflow the target host
/// cannot run, and the enum gives every caller one value to branch on rather
/// than re-establishing provider/platform invariants at each dispatch site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiBackend {
    /// Actions workflows rendered under a platform's workflow directory.
    /// GitLab Actions is nix-only CI; that restriction lives in the renderers.
    Actions { platform: Platform },
    /// Crow CI rendered under `.crow/`. Crow is Forgejo-native: the source
    /// host must be Forgejo, so the backend carries no platform.
    Crow,
}

impl CiBackend {
    /// Validate a `(provider, platform)` request and return the renderable
    /// backend. Rejects pairs simit cannot render instead of guessing.
    pub fn from_parts(provider: CiProvider, platform: Platform) -> Result<Self> {
        match (provider, platform) {
            (CiProvider::Crow, Platform::Forgejo) => Ok(Self::Crow),
            (CiProvider::Crow, other) => bail!(
                "Crow CI workflows can only be generated for the Forgejo platform \
                 (got {}); Crow is a Forgejo-native provider",
                other.as_str()
            ),
            (CiProvider::Actions, platform) => Ok(Self::Actions { platform }),
        }
    }

    pub fn provider(self) -> CiProvider {
        match self {
            Self::Actions { .. } => CiProvider::Actions,
            Self::Crow => CiProvider::Crow,
        }
    }

    pub fn platform(self) -> Platform {
        match self {
            Self::Actions { platform } => platform,
            Self::Crow => Platform::Forgejo,
        }
    }
}

/// Release consumers share the generator's sole-target / CI / Forgejo fallback.
pub fn release_backend(
    cfg: &ProjectConfig,
    platform: Option<Platform>,
    provider: Option<CiProvider>,
) -> Result<CiBackend> {
    let platform = platform
        .or(match (&cfg.release.github, &cfg.release.codeberg) {
            (Some(_), None) => Some(Platform::Github),
            (None, Some(_)) => Some(Platform::Forgejo),
            _ => cfg.ci.platform,
        })
        .unwrap_or(Platform::Forgejo);
    let provider = provider.unwrap_or_else(|| {
        if platform == Platform::Github {
            CiProvider::Actions
        } else {
            cfg.ci.provider.unwrap_or(CiProvider::Actions)
        }
    });
    let backend = CiBackend::from_parts(provider, platform)?;
    cfg.ci
        .validate_required_gate_artifacts_backend(provider, platform)?;
    if (provider != CiProvider::Actions || platform != Platform::Github)
        && let Some(gate) = cfg
            .ci
            .required_gates
            .iter()
            .find(|gate| gate.runtime.is_some())
    {
        bail!(
            "hosted release runtime overrides for required gate `{}` require GitHub Actions; omit the gate runtime to retain legacy release validation",
            gate.id
        );
    }
    if !cfg.release.artifacts.cargo.is_empty()
        && (provider != CiProvider::Actions || platform == Platform::Gitlab)
    {
        bail!("[[release.artifacts.cargo]] requires a GitHub or Forgejo Actions release backend");
    }
    if cfg.release.artifacts.netrc_secret.is_some()
        && (provider != CiProvider::Actions || platform != Platform::Github)
    {
        bail!("[release.artifacts].netrc_secret requires the effective GitHub Actions backend");
    }
    if cfg
        .release
        .windows_signing
        .as_ref()
        .is_some_and(super::config::WindowsSigningConfig::is_signpath)
        && (provider != CiProvider::Actions || platform != Platform::Github)
    {
        bail!(
            "[release.windows_signing] provider = \"signpath\" requires the effective GitHub Actions backend (SignPath verifies GitHub-hosted builds)"
        );
    }
    // PyPI trusts GitHub's OIDC issuer, not Forgejo's.
    if cfg
        .release
        .pypi
        .as_ref()
        .is_some_and(|pypi| pypi.trusted_publishing)
        && cfg.release.publish.policy("pypi")
            != Some(crate::config::ReleasePublisherPolicy::Disabled)
        && (provider != CiProvider::Actions || platform != Platform::Github)
    {
        bail!("[release.pypi].trusted_publishing requires the effective GitHub Actions backend");
    }
    Ok(backend)
}

#[derive(Debug, Clone, Default)]
pub struct CiCliOverrides {
    /// Initialization-only policy, lower precedence than persisted settings.
    pub default_publish_strategy: Option<crate::config::PublishStrategy>,
    pub runtime: Option<RuntimeChoice>,
    pub runner: Option<String>,
    pub windows_runner: Option<String>,
    pub step_runner: Vec<(String, String)>,
    pub reset_step_runners: bool,
    pub granular: bool,
    pub workspace: bool,
    pub workspace_strategy: Option<WorkspaceStrategy>,
    pub publish_strategy: Option<crate::config::PublishStrategy>,
    pub packages: Vec<String>,
    pub with_nextest: Option<bool>,
    pub with_nix_cargo_cache: Option<bool>,
    pub nix_flake_check: Option<bool>,
    pub with_msrv: Option<bool>,
    pub with_audit: Option<bool>,
    pub with_deny: Option<bool>,
    pub with_docs: Option<bool>,
    pub with_artifacts: Option<bool>,
    pub with_pypi_publish: Option<bool>,
    pub publish_crates: Option<bool>,
    pub with_om_ci: Option<bool>,
    pub om_ci_augment: Option<bool>,
    pub omnix_ref: Option<String>,
    pub release_smoke_command: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WorkflowSnapshot {
    pub relative_path: PathBuf,
    pub content: String,
}

#[derive(Debug, Clone, Default)]
pub struct CiInference {
    pub runtime: Option<Runtime>,
    pub runner: Option<String>,
    pub windows_runner: Option<String>,
    pub workspace: Option<bool>,
    pub workspace_strategy: Option<WorkspaceStrategy>,
    pub publish_strategy: Option<crate::config::PublishStrategy>,
    pub packages: Option<Vec<String>>,
    pub all_features: Option<bool>,
    pub unit_tests_only: Option<bool>,
    pub with_nextest: Option<bool>,
    pub with_nix_cargo_cache: Option<bool>,
    pub nix_flake_check: Option<bool>,
    pub with_msrv: Option<bool>,
    pub with_audit: Option<bool>,
    pub with_deny: Option<bool>,
    pub with_docs: Option<bool>,
    pub with_artifacts: Option<bool>,
    pub with_pypi_publish: Option<bool>,
    pub publish_crates: Option<bool>,
    pub required_gates: Option<Vec<crate::config::RequiredGate>>,
    pub om_ci: Option<OmCiMode>,
    pub omnix_ref: Option<String>,
    pub release_smoke_command: Option<String>,
}

impl CiInference {
    pub fn from_workflows(marked: &[WorkflowSnapshot]) -> Result<Self> {
        let marked = marked
            .iter()
            .filter(|workflow| {
                let path = &workflow.relative_path;
                !path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(|name| {
                        name == "manual-gates"
                            || (path.starts_with(".crow") && name.starts_with("manual-"))
                    })
            })
            .cloned()
            .collect::<Vec<_>>();
        if marked.is_empty() {
            return Ok(Self::default());
        }
        let all_content = marked
            .iter()
            .map(|workflow| workflow.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let required_gates = infer_required_gates(&all_content);
        let all_content: String = lines_outside_gates(&all_content).collect();
        let self_check = marked
            .iter()
            .find(|workflow| {
                lines_outside_gates(&workflow.content)
                    .any(|line| line.contains("cargo run -- init ci"))
            })
            .map(|workflow| lines_outside_gates(&workflow.content).collect::<String>());
        let self_check_workspace = self_check
            .as_deref()
            .is_some_and(|content| content.contains(" --workspace"));
        let self_check_packages = self_check
            .as_deref()
            .map_or_else(Vec::new, infer_self_check_packages);
        let suffix_packages = marked
            .iter()
            .filter_map(|workflow| workflow_suffix(&workflow.relative_path))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let (workspace, packages) = if self_check_workspace {
            (Some(true), Some(Vec::new()))
        } else if !self_check_packages.is_empty() {
            (Some(false), Some(self_check_packages))
        } else if !suffix_packages.is_empty() {
            (Some(false), Some(suffix_packages))
        } else {
            (Some(false), Some(Vec::new()))
        };
        let workspace_strategy = all_content
            .contains("--workspace-strategy aggregate")
            .then_some(WorkspaceStrategy::Aggregate)
            .or_else(|| workspace.map(|_| WorkspaceStrategy::Members));

        let runtime = infer_ci_runtime(&marked);
        let nextest_run = |line: &str| {
            line.contains("cargo nextest run") || line.contains("cargo-nextest nextest run")
        };
        Ok(Self {
            runtime: Some(runtime),
            runner: infer_primary_runner_label(&marked, "ci"),
            windows_runner: infer_windows_runner_label(&marked),
            workspace,
            workspace_strategy,
            packages,
            all_features: Some(
                all_content
                    .lines()
                    .filter(|line| {
                        line.contains("cargo test")
                            || nextest_run(line)
                            || line.contains("cargo clippy")
                    })
                    .map(|line| line.contains("--all-features"))
                    .reduce(|left, right| left || right)
                    // Custom and Omnix replacement lanes may only have an MSRV check.
                    .unwrap_or_else(|| all_content.contains("--all-features")),
            ),
            unit_tests_only: Some(all_content.lines().any(|line| {
                (line.contains("cargo test") || nextest_run(line))
                    && (line.contains(" --lib") || line.contains(" --bins"))
            })),
            // Keep these markers in sync with the emitting sites in
            // src/render/ci.rs: optional tool steps, om-ci, and artifact files.
            with_nextest: Some(nextest_run(&all_content)),
            with_nix_cargo_cache: Some(
                all_content.contains("name: Cache Nix Cargo registry + target"),
            ),
            nix_flake_check: (runtime == Runtime::Nix
                && all_content.contains("name: Project checks"))
            .then(|| all_content.contains("nix flake check")),
            with_msrv: Some(
                all_content.contains("      - name: Check MSRV\n")
                    || all_content.contains("name: cargo-msrv")
                    || all_content.lines().any(|line| {
                        line.contains("rustup toolchain install")
                            && line.contains("--profile minimal")
                    }),
            ),
            with_audit: Some(
                all_content.contains("cargo audit")
                    || all_content.contains("cargo-audit audit")
                    || marked.iter().any(crow_audit_step),
            ),
            with_deny: Some(
                all_content.contains("cargo deny check")
                    || all_content.contains("cargo-deny deny check"),
            ),
            with_docs: Some(all_content.lines().any(|line| {
                line.contains("cargo doc")
                    && line.contains("--no-deps")
                    && line.contains("--all-features")
            })),
            with_artifacts: Some(marked.iter().any(|workflow| {
                workflow_name(&workflow.relative_path) == Some("release-artifacts")
            })),
            with_pypi_publish: Some(
                marked
                    .iter()
                    .any(|workflow| workflow_name(&workflow.relative_path) == Some("publish-pypi")),
            ),
            publish_crates: Some(marked.iter().any(|workflow| {
                matches!(
                    workflow_name(&workflow.relative_path),
                    Some("publish-crate" | "publish-workspace" | "release-plz")
                )
            })),
            publish_strategy: Some(infer_publish_strategy(&marked)),
            required_gates: Some(required_gates),
            om_ci: Some(infer_om_ci_mode(&all_content)),
            omnix_ref: infer_omnix_ref(&all_content),
            release_smoke_command: infer_release_smoke_command(&all_content),
        })
    }
}

#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Each resolved switch independently selects a CI capability"
)]
pub struct ResolvedCiInputs {
    pub runtime: Runtime,
    cargo_over_meaningful_flake: bool,
    pub runner: Option<String>,
    pub windows_runner: Option<String>,
    pub runner_profile: Option<crate::config::RunnerProfile>,
    pub k8s_consolidation: crate::config::K8sConsolidation,
    pub allow_public_k8s_pool: bool,
    pub step_runners: BTreeMap<String, String>,
    pub granular: bool,
    pub workspace: bool,
    pub workspace_strategy: WorkspaceStrategy,
    pub publish_strategy: crate::config::PublishStrategy,
    pub packages: Vec<String>,
    pub required_gates: Vec<crate::config::RequiredGate>,
    pub all_features: bool,
    pub unit_tests_only: bool,
    pub with_nextest: bool,
    pub with_nix_cargo_cache: bool,
    pub nix_flake_check: bool,
    default_nix_flake_check: bool,
    pub with_msrv: bool,
    pub with_audit: bool,
    pub with_deny: bool,
    pub with_docs: bool,
    pub with_artifacts: bool,
    pub with_pypi_publish: bool,
    pub publish_crates: bool,
    pub om_ci: OmCiMode,
    pub omnix_ref: String,
    pub release_smoke_command: Option<String>,
}

impl ResolvedCiInputs {
    pub fn resolve(
        workspace_root: &Path,
        cfg: &ProjectConfig,
        cli: &CiCliOverrides,
        inference: Option<&CiInference>,
    ) -> Result<Self> {
        let config = CiConfigLayer::load(workspace_root, cfg)?;
        let inference = inference.cloned().unwrap_or_default();
        let runtime = if let Some(choice) = cli.runtime {
            resolve_runtime_choice(choice, workspace_root)?
        } else if let Some(runtime) = config.runtime {
            validate_config_runtime(runtime, workspace_root)?;
            runtime
        } else if let Some(runtime) = inference.runtime {
            runtime
        } else {
            auto_runtime(workspace_root)?
        };
        cfg.ci.validate_format_runtime(runtime)?;
        let cargo_lanes = runtime == Runtime::Cargo && cfg.ci.independent_lanes;
        let default_nix_flake_check = !cargo_lanes;
        let nix_flake_check = cli
            .nix_flake_check
            .or(config.nix_flake_check)
            .or(inference.nix_flake_check.filter(|_| !cargo_lanes))
            .unwrap_or(default_nix_flake_check);
        if cargo_lanes && nix_flake_check && !workspace_root.join("flake.nix").is_file() {
            bail!(
                "[ci].nix_flake_check = true with Cargo independent_lanes requires flake.nix at the workspace root; omit it for native Rust CI only"
            );
        }

        let replace_om_ci = cli
            .with_om_ci
            .or(config.om_ci)
            .or(inference.om_ci.map(|mode| mode != OmCiMode::Off))
            .unwrap_or(false);
        let augment_om_ci = cli
            .om_ci_augment
            .or(config.om_ci_augment)
            .or(inference.om_ci.map(|mode| mode == OmCiMode::Augment))
            .unwrap_or(false);
        let om_ci = match (replace_om_ci || augment_om_ci, augment_om_ci) {
            (false, _) => OmCiMode::Off,
            (true, true) => OmCiMode::Augment,
            (true, false) => OmCiMode::Replace,
        };

        let (workspace, packages) = if !cli.packages.is_empty() {
            (false, cli.packages.clone())
        } else if cli.workspace || config.workspace == Some(true) {
            (true, Vec::new())
        } else if let Some(packages) = config.packages {
            (false, packages)
        } else if let Some(workspace) = config.workspace {
            (workspace, Vec::new())
        } else if inference.workspace == Some(true) {
            (true, Vec::new())
        } else if let Some(packages) = inference.packages {
            (false, packages)
        } else {
            (inference.workspace.unwrap_or(false), Vec::new())
        };
        let workspace_strategy = cli
            .workspace_strategy
            .or_else(|| {
                (cfg.ci.workspace_strategy != WorkspaceStrategy::Members)
                    .then_some(cfg.ci.workspace_strategy)
            })
            .or(inference.workspace_strategy)
            .unwrap_or_default();
        if workspace_strategy == WorkspaceStrategy::Aggregate
            && (!workspace || !packages.is_empty())
        {
            bail!("aggregate workspace CI requires --workspace and no --package selectors");
        }

        let with_nix_cargo_cache = cli
            .with_nix_cargo_cache
            .or(config.with_nix_cargo_cache)
            .or(inference.with_nix_cargo_cache)
            .unwrap_or(false);
        if with_nix_cargo_cache && runtime != Runtime::Nix {
            bail!("simit project config: with_nix_cargo_cache requires runtime = \"nix\"");
        }
        if with_nix_cargo_cache
            && cfg
                .ci
                .extra_env
                .keys()
                .any(|key| matches!(key.as_str(), "CARGO_HOME" | "CARGO_TARGET_DIR"))
        {
            bail!(
                "simit project config: with_nix_cargo_cache cannot be combined with CARGO_HOME or CARGO_TARGET_DIR overrides"
            );
        }

        let newly_enabled_publishing = cli.publish_crates == Some(true)
            && !cfg.ci.publish_crates
            && !cfg.ci.with_artifacts
            && inference.publish_crates != Some(true)
            && inference.with_artifacts != Some(true);
        let publish_strategy = cli
            .publish_strategy
            .or(config.publish_strategy)
            .or_else(|| {
                newly_enabled_publishing
                    .then_some(cli.default_publish_strategy)
                    .flatten()
                    .or(inference.publish_strategy)
            })
            .unwrap_or_default();
        let required_gates = if cfg.ci.required_gates.is_empty() {
            // A gate moved to `manual_gates` must not be re-inferred from the old ci.yaml.
            let mut inferred = inference.required_gates.unwrap_or_default();
            inferred.retain(|gate| {
                cfg.ci
                    .manual_gates
                    .iter()
                    .all(|manual| manual.id != gate.id)
            });
            inferred
        } else {
            cfg.ci.required_gates.clone()
        };
        let publish_crates = cli
            .publish_crates
            .or(config.publish_crates)
            .or(inference.publish_crates)
            .unwrap_or(false);
        if publish_crates && publish_strategy == crate::config::PublishStrategy::ReleasePlz {
            crate::render::release_plz::validate_gate_runtimes(&required_gates, runtime)?;
        }
        if cfg.ci.runner_profile.is_some() {
            if runtime != Runtime::Nix {
                bail!(
                    "[ci].runner_profile = \"canix-k8s-v1\" requires --runtime nix (GitHub Actions + Nix)"
                );
            }
            if let Some(cli_runner) = cli.runner.as_deref() {
                crate::render::ci::k8s_profile::hosted_ubuntu_fallback_for_label(cli_runner)?;
            }
        }

        Ok(Self {
            runtime,
            cargo_over_meaningful_flake: runtime == Runtime::Cargo
                && (meaningful_flake_outputs(workspace_root)?
                    || (cli.runtime == Some(RuntimeChoice::Cargo)
                        && workspace_root.join("flake.nix").exists())),
            runner: cli.runner.clone().or(config.runner).or(inference.runner),
            granular: cli.granular,
            windows_runner: cli
                .windows_runner
                .clone()
                .or(config.windows_runner)
                .or(inference.windows_runner),
            runner_profile: cfg.ci.runner_profile,
            k8s_consolidation: cfg.ci.effective_k8s_consolidation(),
            allow_public_k8s_pool: cfg.ci.allow_public_k8s_pool,
            step_runners: {
                let mut m = if cli.reset_step_runners {
                    BTreeMap::new()
                } else {
                    config.step_runners.unwrap_or_default()
                };
                for (step, runner) in &cli.step_runner {
                    m.insert(step.clone(), runner.clone());
                }
                m
            },
            workspace,
            workspace_strategy,
            publish_strategy,
            packages,
            required_gates,
            all_features: config
                .all_features
                .or(inference.all_features)
                .unwrap_or(true),
            unit_tests_only: config
                .unit_tests_only
                .or(inference.unit_tests_only)
                .unwrap_or(false),
            with_nextest: cli
                .with_nextest
                .or(config.with_nextest)
                .or(inference.with_nextest)
                .unwrap_or(false),
            with_nix_cargo_cache,
            nix_flake_check,
            default_nix_flake_check,
            with_msrv: cli
                .with_msrv
                .or(config.with_msrv)
                .or(inference.with_msrv)
                .unwrap_or(false),
            with_audit: cli
                .with_audit
                .or(config.with_audit)
                .or(inference.with_audit)
                .unwrap_or(false),
            with_deny: cli
                .with_deny
                .or(config.with_deny)
                .or(inference.with_deny)
                .unwrap_or(false),
            with_docs: cli
                .with_docs
                .or(config.with_docs)
                .or(inference.with_docs)
                .unwrap_or(false),
            with_artifacts: cli
                .with_artifacts
                .or(config.with_artifacts)
                .or(inference.with_artifacts)
                .unwrap_or(false),
            with_pypi_publish: cli
                .with_pypi_publish
                .or(config.with_pypi_publish)
                .or(inference.with_pypi_publish)
                .unwrap_or(false),
            publish_crates,
            om_ci,
            omnix_ref: cli
                .omnix_ref
                .clone()
                .or(config.omnix_ref)
                .or(inference.omnix_ref)
                .unwrap_or_else(|| OMNIX_REF_DEFAULT.to_owned()),
            release_smoke_command: cli
                .release_smoke_command
                .clone()
                .or_else(|| cfg.release.smoke.command.clone())
                .or(inference.release_smoke_command),
        })
    }

    pub(crate) fn nix_flake_check_override(&self) -> Option<bool> {
        (self.nix_flake_check != self.default_nix_flake_check).then_some(self.nix_flake_check)
    }

    pub fn ci_options(
        &self,
        cfg: &ProjectConfig,
        with_artifacts: bool,
        omnix_ref: String,
    ) -> CiOptions {
        CiOptions {
            tag_prefix: cfg.release.tag_prefix,
            nix_setup_action_ref: cfg.ci.nix_setup_action_ref.clone(),
            runner_profile: self.runner_profile,
            k8s_consolidation: self.k8s_consolidation,
            allow_public_k8s_pool: self.allow_public_k8s_pool,
            k8s_kvm_primary: crate::render::ci::k8s_profile::config_requires_primary_kvm(&cfg.ci),
            k8s_kvm_installables: cfg.ci.nix_build.kvm_installables.clone(),
            partial_workspace_selection: false,
            nix_builds: cfg.ci.nix_builds.clone(),
            components: cfg.ci.components.clone(),
            repository_checks: true,
            workspace_has_doctests: false,
            workspace_has_non_empty_default_feature: false,
            workspace_has_any_feature: false,
            workspace_lib_members: Vec::new(),
            workspace_bin_members: Vec::new(),
            lib_has_any_feature: false,
            lib_has_non_empty_default_feature: false,
            bin_has_any_feature: false,
            bin_has_non_empty_default_feature: false,
            workspace_has_binary: false,
            exclude_packages: cfg.ci.exclude_packages.clone(),
            package_features: cfg.ci.package_features.clone(),
            clippy_all_targets: cfg.ci.clippy_all_targets.unwrap_or(true),
            format_all_rust_files: cfg.ci.format_all_rust_files,
            format_excludes: cfg.ci.format_excludes.clone(),
            format_edition: None,
            all_features: self.all_features,
            unit_tests_only: self.unit_tests_only,
            nix_substituters: cfg.release.artifacts.substituters.clone(),
            nix_trusted_public_keys: cfg.release.artifacts.trusted_public_keys.clone(),
            ci_nix_substituters: cfg.ci_cache_artifacts().substituters,
            ci_nix_trusted_public_keys: cfg.ci_cache_artifacts().trusted_public_keys,
            with_nextest: self.with_nextest,
            with_nix_cargo_cache: self.with_nix_cargo_cache,
            nix_flake_check: self.nix_flake_check,
            independent_lanes: cfg.ci.independent_lanes,
            single_pass: cfg.ci.single_pass,
            separate_events: cfg.ci.separate_events,
            push_branches: cfg.ci.push_branches.clone(),
            with_msrv: self.with_msrv,
            with_audit: self.with_audit,
            with_deny: self.with_deny,
            with_docs: self.with_docs,
            with_artifacts,
            with_pypi_publish: self.with_pypi_publish,
            pypi_token_secret: cfg
                .ci
                .pypi_token_secret
                .clone()
                .unwrap_or_else(|| "PYPI_TOKEN".to_owned()),
            pypi_trusted_publishing: cfg.ci.pypi_trusted_publishing,
            publish_crates: self.publish_crates,
            source_submodules: false,
            cargo_manifest: None,
            required_gates: self.required_gates.clone(),
            om_ci: self.om_ci,
            omnix_ref,
            release_smoke_command: self.release_smoke_command.clone(),
            extra_setup: cfg.ci.extra_setup.clone(),
            extra_env: cfg
                .ci
                .extra_env
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            required_secrets: cfg.ci.required_secrets.clone(),
            required_env: cfg.ci.required_env.clone(),
            workspace_strategy: self.workspace_strategy,
            package_scoped: false,
            check_command: cfg.ci.check_command.clone(),
            homebrew: None,
            chocolatey: None,
            scoop: None,
        }
    }

    pub fn persisted_ci(
        &self,
        cfg: &ProjectConfig,
        platform: Platform,
        with_artifacts: bool,
        omnix_ref: &str,
        runner: Option<String>,
        windows_runner: Option<String>,
    ) -> CiConfig {
        let mut ci = cfg.ci.clone();
        ci.platform = Some(platform);
        // A meaningful flake would otherwise infer Nix without generated workflows.
        ci.runtime = (self.runtime != Runtime::Cargo
            || self.cargo_over_meaningful_flake
            || ci.runtime.is_some()
            || ci.independent_lanes
            || ci.crow.requires_cargo())
        .then_some(self.runtime);
        // Native system runners replace the single runner, and config
        // validation rejects both together.
        ci.runner = runner.filter(|_| ci.nix_system_runners.is_empty());
        ci.windows_runner = windows_runner;
        ci.runner_profile = self.runner_profile;
        ci.k8s_consolidation = cfg.ci.k8s_consolidation;
        ci.allow_public_k8s_pool = self.allow_public_k8s_pool;
        ci.workspace = self.workspace;
        ci.workspace_strategy = self.workspace_strategy;
        ci.publish_strategy = self.publish_strategy;
        ci.required_gates.clone_from(&self.required_gates);
        ci.packages.clone_from(&self.packages);
        ci.all_features = (!self.all_features).then_some(false);
        ci.unit_tests_only = self.unit_tests_only;
        ci.with_nextest = self.with_nextest;
        ci.with_nix_cargo_cache = self.with_nix_cargo_cache;
        ci.nix_flake_check = self.nix_flake_check_override();
        ci.with_msrv = self.with_msrv;
        ci.with_audit = self.with_audit;
        ci.with_deny = self.with_deny;
        ci.with_docs = self.with_docs;
        ci.with_artifacts = with_artifacts;
        ci.with_pypi_publish = self.with_pypi_publish;
        ci.publish_crates = self.publish_crates;
        ci.step_runners = self.step_runners.clone();
        ci.om_ci = self.om_ci != OmCiMode::Off;
        ci.om_ci_augment = self.om_ci == OmCiMode::Augment;
        ci.omnix_ref = (self.om_ci != OmCiMode::Off && omnix_ref != OMNIX_REF_DEFAULT)
            .then(|| omnix_ref.to_owned());
        ci
    }
}

/// Resolve the metadata shared by CI generation and registry drift checks.
pub(crate) fn apply_cargo_metadata(
    options: &mut CiOptions,
    metadata: &crate::cargo::Metadata,
) -> Result<()> {
    if options.format_all_rust_files {
        options.format_edition = crate::cargo::rustfmt_edition(metadata).ok();
    }
    if options.workspace_strategy != WorkspaceStrategy::Aggregate {
        if !options.exclude_packages.is_empty() || !options.package_features.is_empty() {
            bail!(
                "[ci].exclude_packages and package_features require workspace_strategy = \"aggregate\""
            );
        }
        return Ok(());
    }
    let members: BTreeMap<_, _> = metadata
        .packages
        .iter()
        .filter(|package| metadata.workspace_members.contains(&package.id))
        .map(|package| (package.name.as_str(), package))
        .collect();
    for name in &options.exclude_packages {
        if !members.contains_key(name.as_str()) {
            bail!("[ci].exclude_packages: `{name}` is not a workspace member");
        }
    }
    for (name, features) in &options.package_features {
        let Some(package) = members.get(name.as_str()) else {
            bail!("[ci].package_features: `{name}` is not a workspace member");
        };
        for feature in features {
            if !package.features.contains_key(feature) {
                bail!("[ci].package_features: `{name}` has no feature `{feature}`");
            }
        }
    }
    let mut any_selected = false;
    for package in members
        .values()
        .filter(|package| !options.exclude_packages.contains(&package.name))
    {
        any_selected = true;
        options.workspace_has_doctests |= package.has_doctests();
        let has_any_feature = package.has_any_feature();
        let has_non_empty_default_feature = package.has_non_empty_default_feature();
        options.workspace_has_non_empty_default_feature |= has_non_empty_default_feature;
        options.workspace_has_any_feature |= has_any_feature;
        options.workspace_has_binary |= package.has_binary_target();
        if package.has_library_target() {
            options.workspace_lib_members.push(package.name.clone());
            options.lib_has_any_feature |= has_any_feature;
            options.lib_has_non_empty_default_feature |= has_non_empty_default_feature;
        } else if package.has_binary_target() {
            options.workspace_bin_members.push(package.name.clone());
            options.bin_has_any_feature |= has_any_feature;
            options.bin_has_non_empty_default_feature |= has_non_empty_default_feature;
        } else if options.unit_tests_only || !options.clippy_all_targets {
            bail!(
                "workspace member `{}` has neither a lib nor a bin target; exclude it or enable other targets",
                package.name
            );
        }
    }
    if !any_selected {
        bail!("[ci].exclude_packages excludes every workspace member");
    }
    Ok(())
}

pub(crate) fn crow_aggregate_package<'a>(
    options: &CiOptions,
    packages: &'a [crate::cargo::Package],
) -> Option<&'a crate::cargo::Package> {
    if options.workspace_strategy != WorkspaceStrategy::Aggregate {
        return None;
    }
    packages
        .iter()
        .filter(|package| !options.exclude_packages.contains(&package.name))
        .max_by_key(|package| {
            package
                .rust_version
                .as_deref()
                .map(crate::cargo::rust_version_key)
        })
}

#[derive(Debug, Clone, Default)]
struct CiConfigLayer {
    runtime: Option<Runtime>,
    runner: Option<String>,
    windows_runner: Option<String>,
    step_runners: Option<BTreeMap<String, String>>,
    workspace: Option<bool>,
    packages: Option<Vec<String>>,
    all_features: Option<bool>,
    unit_tests_only: Option<bool>,
    with_nextest: Option<bool>,
    with_nix_cargo_cache: Option<bool>,
    nix_flake_check: Option<bool>,
    with_msrv: Option<bool>,
    with_audit: Option<bool>,
    with_deny: Option<bool>,
    with_docs: Option<bool>,
    with_artifacts: Option<bool>,
    with_pypi_publish: Option<bool>,
    publish_crates: Option<bool>,
    publish_strategy: Option<crate::config::PublishStrategy>,
    om_ci: Option<bool>,
    om_ci_augment: Option<bool>,
    omnix_ref: Option<String>,
}

impl CiConfigLayer {
    fn load(workspace_root: &Path, cfg: &ProjectConfig) -> Result<Self> {
        if let Some(ci) = ProjectConfig::ci_declaration(workspace_root)? {
            return Ok(Self::from_table(ci.as_table_like(), cfg));
        }
        let mut layer = Self::from_non_simit_config(cfg);
        if workspace_root.join("flake.nix").exists()
            && crate::config::flake_declares_simit_config(&workspace_root.join("flake.nix"))?
        {
            // This source cannot be rewritten: retain its policy until the
            // operator changes the flake declaration explicitly.
            layer.publish_strategy = Some(cfg.ci.publish_strategy);
            layer.publish_crates = Some(cfg.ci.publish_crates);
        }
        Ok(layer)
    }

    fn from_table(ci_table: Option<&dyn toml_edit::TableLike>, cfg: &ProjectConfig) -> Self {
        let step_runners = present(ci_table, "step_runners").and_then(|()| {
            let m = &cfg.ci.step_runners;
            if m.is_empty() { None } else { Some(m.clone()) }
        });

        Self {
            runtime: present(ci_table, "runtime").and(cfg.ci.runtime),
            runner: present(ci_table, "runner").and_then(|()| cfg.ci.runner.clone()),
            windows_runner: present(ci_table, "windows_runner")
                .and_then(|()| cfg.ci.windows_runner.clone()),
            workspace: present(ci_table, "workspace").map(|()| cfg.ci.workspace),
            step_runners,
            packages: present(ci_table, "packages").map(|()| cfg.ci.packages.clone()),
            all_features: present(ci_table, "all_features").and(cfg.ci.all_features),
            unit_tests_only: present(ci_table, "unit_tests_only").map(|()| cfg.ci.unit_tests_only),
            with_nextest: present(ci_table, "with_nextest").map(|()| cfg.ci.with_nextest),
            with_nix_cargo_cache: present(ci_table, "with_nix_cargo_cache")
                .map(|()| cfg.ci.with_nix_cargo_cache),
            nix_flake_check: present(ci_table, "nix_flake_check").and(cfg.ci.nix_flake_check),
            with_msrv: present(ci_table, "with_msrv").map(|()| cfg.ci.with_msrv),
            with_audit: present(ci_table, "with_audit").map(|()| cfg.ci.with_audit),
            with_deny: present(ci_table, "with_deny").map(|()| cfg.ci.with_deny),
            with_docs: present(ci_table, "with_docs").map(|()| cfg.ci.with_docs),
            with_artifacts: present(ci_table, "with_artifacts").map(|()| cfg.ci.with_artifacts),
            with_pypi_publish: present(ci_table, "with_pypi_publish")
                .map(|()| cfg.ci.with_pypi_publish),
            publish_crates: present(ci_table, "publish_crates").map(|()| cfg.ci.publish_crates),
            publish_strategy: present(ci_table, "publish_strategy")
                .map(|()| cfg.ci.publish_strategy),
            om_ci: present(ci_table, "om_ci").map(|()| cfg.ci.om_ci),
            om_ci_augment: present(ci_table, "om_ci_augment").map(|()| cfg.ci.om_ci_augment),
            omnix_ref: present(ci_table, "omnix_ref").and_then(|()| cfg.ci.omnix_ref.clone()),
        }
    }

    fn from_non_simit_config(cfg: &ProjectConfig) -> Self {
        let step_runners = if cfg.ci.step_runners.is_empty() {
            None
        } else {
            Some(cfg.ci.step_runners.clone())
        };
        Self {
            runtime: cfg.ci.runtime,
            runner: cfg.ci.runner.clone(),
            windows_runner: cfg.ci.windows_runner.clone(),
            step_runners,
            workspace: cfg.ci.workspace.then_some(true),
            packages: (!cfg.ci.packages.is_empty()).then(|| cfg.ci.packages.clone()),
            all_features: cfg.ci.all_features,
            unit_tests_only: cfg.ci.unit_tests_only.then_some(true),
            with_nextest: cfg.ci.with_nextest.then_some(true),
            with_nix_cargo_cache: cfg.ci.with_nix_cargo_cache.then_some(true),
            nix_flake_check: cfg.ci.nix_flake_check,
            with_msrv: cfg.ci.with_msrv.then_some(true),
            with_audit: cfg.ci.with_audit.then_some(true),
            with_deny: cfg.ci.with_deny.then_some(true),
            with_docs: cfg.ci.with_docs.then_some(true),
            with_artifacts: cfg.ci.with_artifacts.then_some(true),
            with_pypi_publish: cfg.ci.with_pypi_publish.then_some(true),
            publish_crates: cfg.ci.publish_crates.then_some(true),
            publish_strategy: (cfg.ci.publish_strategy != crate::config::PublishStrategy::Members)
                .then_some(cfg.ci.publish_strategy),
            om_ci: cfg.ci.om_ci.then_some(true),
            om_ci_augment: cfg.ci.om_ci_augment.then_some(true),
            omnix_ref: cfg.ci.omnix_ref.clone(),
        }
    }
}

fn present(table: Option<&dyn toml_edit::TableLike>, key: &str) -> Option<()> {
    table.and_then(|table| table.contains_key(key).then_some(()))
}

fn resolve_runtime_choice(choice: RuntimeChoice, workspace_root: &Path) -> Result<Runtime> {
    match choice {
        RuntimeChoice::Auto => auto_runtime(workspace_root),
        RuntimeChoice::Cargo => Ok(Runtime::Cargo),
        RuntimeChoice::Nix => {
            if !workspace_root.join("flake.nix").exists() {
                bail!("--runtime nix requires flake.nix at the workspace root");
            }
            Ok(Runtime::Nix)
        }
    }
}

fn auto_runtime(workspace_root: &Path) -> Result<Runtime> {
    if meaningful_flake_outputs(workspace_root)? {
        Ok(Runtime::Nix)
    } else {
        Ok(Runtime::Cargo)
    }
}

fn meaningful_flake_outputs(workspace_root: &Path) -> Result<bool> {
    let path = workspace_root.join("flake.nix");
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    Ok([
        "packages",
        "apps",
        "checks",
        "devShells",
        "nixosModules",
        "nixosModule",
        "homeModules",
        "homeModule",
        "lib =",
        "lib.",
    ]
    .iter()
    .any(|needle| content.contains(needle)))
}

fn validate_config_runtime(runtime: Runtime, workspace_root: &Path) -> Result<()> {
    if runtime == Runtime::Nix && !workspace_root.join("flake.nix").exists() {
        bail!("[ci].runtime = \"nix\" requires flake.nix at the workspace root");
    }
    Ok(())
}

// Gate commands (e.g. a Nix gate using cargo-nextest) are not evidence of
// project-wide runtime or tool settings.
fn lines_outside_gates(content: &str) -> impl Iterator<Item = &str> {
    let (mut gate_job, mut gate_step) = (false, false);
    content.split_inclusive('\n').filter(move |line| {
        if let Some(key) = line.strip_prefix("  ").filter(|key| !key.starts_with(' ')) {
            gate_job = key.starts_with("gate-") && key.trim_end().ends_with(':');
        }
        if let Some(step) = line.strip_prefix("      - ") {
            gate_step = step.starts_with("name: Required gate ");
        } else if !line.trim().is_empty() && !line.starts_with("        ") {
            gate_step = false;
        }
        !gate_job && !gate_step
    })
}

fn infer_ci_runtime(marked: &[WorkflowSnapshot]) -> Runtime {
    let Some(ci_workflow) = marked
        .iter()
        .find(|workflow| workflow_name(&workflow.relative_path) == Some("ci"))
        .or_else(|| {
            marked
                .iter()
                .find(|workflow| workflow_name(&workflow.relative_path) == Some("publish-crate"))
        })
        .or_else(|| {
            marked
                .iter()
                .find(|workflow| workflow_name(&workflow.relative_path) == Some("publish-pypi"))
        })
    else {
        return Runtime::Cargo;
    };

    // Independent flake lanes and dedicated gate jobs do not select the Rust runtime.
    let mut core = lines_outside_gates(&ci_workflow.content)
        .take_while(|line| !matches!(*line, "  evaluation:\n" | "  realization:\n"));
    if core.any(|line| {
        matches!(
            line,
            "      - name: Install Nix\n" | "      - name: Build package\n"
        ) || line.contains("run: nix flake check")
            || line.contains("run: nix develop -c cargo")
    }) {
        Runtime::Nix
    } else {
        Runtime::Cargo
    }
}

fn infer_primary_runner_label(marked: &[WorkflowSnapshot], workflow_kind: &str) -> Option<String> {
    let workflow = marked
        .iter()
        .find(|workflow| workflow_name(&workflow.relative_path) == Some(workflow_kind))
        .or_else(|| {
            (workflow_kind == "publish-crate")
                .then(|| {
                    marked.iter().find(|workflow| {
                        workflow_name(&workflow.relative_path) == Some("release-artifacts")
                    })
                })
                .flatten()
        })?;
    single_runs_on_label(&workflow.content, 0)
}

fn infer_windows_runner_label(marked: &[WorkflowSnapshot]) -> Option<String> {
    let workflow = marked
        .iter()
        .find(|workflow| workflow_name(&workflow.relative_path) == Some("release-artifacts"))?;
    single_runs_on_label(&workflow.content, 1)
}

fn single_runs_on_label(content: &str, occurrence: usize) -> Option<String> {
    let line = content
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("runs-on: "))
        .nth(occurrence)?
        .trim();
    if line.starts_with('[') || line.contains("${{") {
        return None;
    }
    Some(line.trim_matches('"').to_owned())
}

fn infer_om_ci_mode(content: &str) -> OmCiMode {
    if !content.contains("      - name: Run om ci\n") {
        return OmCiMode::Off;
    }
    if content.contains("run: nix flake check") {
        OmCiMode::Augment
    } else {
        OmCiMode::Replace
    }
}

fn infer_omnix_ref(content: &str) -> Option<String> {
    content
        .lines()
        .find_map(|line| line.trim_start().strip_prefix("OMNIX_REF: "))
        .map(shell_unquote)
}

fn infer_release_smoke_command(content: &str) -> Option<String> {
    content.lines().find_map(|line| {
        line.trim_start()
            .strip_prefix(
                "VERSION=\"${GITHUB_REF_NAME:-${FORGE_REF_NAME:-${CODEBERG_REF_NAME:-}}}\"",
            )
            .map(|_| ())
    })?;

    content.lines().find_map(|line| {
        let trimmed = line.trim_start();
        trimmed
            .strip_suffix(" \"$VERSION\" release")
            .and_then(|value| value.strip_prefix(""))
            .filter(|value| !value.is_empty())
            .filter(|value| !value.starts_with("if [ -z \"$VERSION\" ]"))
            .filter(|value| !value.starts_with("test -n \"$VERSION\""))
            .filter(|value| !value.starts_with("mkdir -p release"))
            .filter(|value| !value.starts_with("set -euo pipefail"))
            .map(shell_unquote)
    })
}

fn infer_self_check_packages(content: &str) -> Vec<String> {
    content
        .lines()
        .filter(|line| line.contains("cargo run -- init ci"))
        .flat_map(|line| {
            let mut packages = Vec::new();
            let mut parts = line.split_whitespace();
            while let Some(part) = parts.next() {
                if part == "--package"
                    && let Some(package) = parts.next()
                {
                    packages.push(shell_unquote(package));
                }
            }
            packages
        })
        .collect()
}

fn infer_publish_strategy(marked: &[WorkflowSnapshot]) -> crate::config::PublishStrategy {
    if marked.iter().any(|workflow| {
        workflow
            .relative_path
            .file_stem()
            .is_some_and(|stem| stem == "release-plz")
    }) {
        return crate::config::PublishStrategy::ReleasePlz;
    }
    let coordinated = marked.iter().any(|workflow| {
        workflow
            .relative_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem == "publish-workspace")
            && workflow.content.contains("coordinated workspace publish")
    });
    if coordinated {
        crate::config::PublishStrategy::Coordinated
    } else {
        crate::config::PublishStrategy::Members
    }
}

/// Infer required gates from the stable `Required gate <id>` job/step marker.
/// The `run` line following the marker is captured verbatim so `--check`
/// round-trips deterministically; full fidelity (timeouts, env) comes from
/// `[ci.required_gates]` config, which remains the source of truth.
fn infer_required_gates(content: &str) -> Vec<crate::config::RequiredGate> {
    let mut gates = Vec::new();
    let mut lines = content.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim_start();
        let Some(id) = trimmed
            .strip_prefix("- name: Required gate ")
            .map(str::trim)
        else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        // Next `run:` line (possibly `run: <cmd>` or `run: |` block with one line).
        let mut run = String::new();
        let mut timeout_minutes = 30u64;
        for probe in lines.by_ref() {
            let probe_trim = probe.trim_start();
            if let Some(value) = probe_trim.strip_prefix("run: ") {
                value.trim().clone_into(&mut run);
                // `run: |` block: capture the single indented command line.
                if run == "|" {
                    run = String::new();
                    continue;
                }
                break;
            } else if probe_trim == "run: |" {
                continue;
            } else if !run.is_empty()
                && !probe_trim.is_empty()
                && !probe_trim.starts_with('-')
                && !probe_trim.starts_with("env:")
                && !probe_trim.starts_with("timeout")
            {
                // Continuation of a `run: |` block (single-line gates only).
                if run.is_empty() {
                    probe_trim.clone_into(&mut run);
                    break;
                }
            }
            if probe_trim.starts_with("- name:") || probe_trim.starts_with("jobs:") {
                break;
            }
            if let Some(value) = probe_trim.strip_prefix("timeout-minutes: ") {
                timeout_minutes = value.trim().parse().unwrap_or(30);
            }
        }
        if run.is_empty() || run == "|" {
            continue;
        }
        gates.push(crate::config::RequiredGate {
            secret: None,
            id: id.to_owned(),
            run,
            runtime: None,
            timeout_minutes,
            env: BTreeMap::new(),
            artifacts: None,
        });
    }
    gates.sort_by(|a, b| a.id.cmp(&b.id));
    gates.dedup_by(|a, b| a.id == b.id);
    gates
}

fn workflow_name(path: &Path) -> Option<&str> {
    let stem = path.file_stem()?.to_str()?;
    if stem == "ci" || stem == "build" || stem.starts_with("ci-") || stem.starts_with("build-") {
        Some("ci")
    } else if stem == "publish-workspace" {
        Some("publish-workspace")
    } else if stem == "publish-crate" || stem.starts_with("publish-crate-") {
        Some("publish-crate")
    } else if stem == "release-artifacts" || stem.starts_with("release-artifacts-") {
        Some("release-artifacts")
    } else if stem == "publish-pypi" {
        Some("publish-pypi")
    } else {
        None
    }
}

/// A Crow build workflow (YAML, or Jsonnet: JSON behind `//` header lines) with a
/// `cargo-audit` step. Only `steps[].name` counts: labels and prebuild
/// qualification steps can carry the same text.
fn crow_audit_step(workflow: &WorkflowSnapshot) -> bool {
    if !workflow.relative_path.starts_with(".crow")
        || workflow_name(&workflow.relative_path) != Some("ci")
    {
        return false;
    }
    let has_step = |steps: Option<&Vec<serde_json::Value>>| {
        steps.is_some_and(|steps| steps.iter().any(|step| step["name"] == "cargo-audit"))
    };
    if workflow.relative_path.extension() == Some("jsonnet".as_ref()) {
        // serde_yaml rejects some valid JSON (e.g. a raw U+0080), so parse it as JSON.
        let body = workflow
            .content
            .lines()
            .filter(|line| !line.starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        serde_json::from_str::<serde_json::Value>(&body)
            .is_ok_and(|json| has_step(json["steps"].as_array()))
    } else {
        serde_yaml::from_str::<serde_json::Value>(&workflow.content)
            .is_ok_and(|yaml| has_step(yaml["steps"].as_array()))
    }
}

fn workflow_suffix(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    stem.strip_prefix("ci-")
        .or_else(|| stem.strip_prefix("publish-crate-"))
        .or_else(|| stem.strip_prefix("release-artifacts-"))
        .or_else(|| stem.strip_prefix("publish-pypi-"))
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audit(files: &[(&str, &str)]) -> Option<bool> {
        let marked: Vec<_> = files
            .iter()
            .map(|(path, content)| WorkflowSnapshot {
                relative_path: PathBuf::from(path),
                content: (*content).to_owned(),
            })
            .collect();
        CiInference::from_workflows(&marked).unwrap().with_audit
    }

    #[test]
    fn crow_audit_gate_is_inferred_from_build_steps_only() {
        let yaml = "steps:\n  - name: cargo-audit\n    commands: [x]\n";
        let jsonnet = "// Generated by simit.\n{\n  \"steps\": [\n    {\n      \"name\": \"cargo-audit\"\n    }\n  ]\n}\n";
        assert_eq!(audit(&[(".crow/build.yaml", yaml)]), Some(true));
        assert_eq!(audit(&[(".crow/build-core.jsonnet", jsonnet)]), Some(true));
        // Valid JSON that serde_yaml rejects (raw C1 control) must still be recognised.
        let escaped = "// Generated by simit.\n{\n  \"steps\": [\n    {\n      \"name\": \"setup\",\n      \"commands\": [\"printf abc\u{0080}xyz\"]\n    },\n    {\n      \"name\": \"cargo-audit\"\n    }\n  ]\n}\n";
        assert_eq!(audit(&[(".crow/build.jsonnet", escaped)]), Some(true));
        // A label or a prebuild qualification step with the same text is not the gate.
        let label = "labels:\n  name: cargo-audit\nsteps:\n  - name: test\n";
        let qualify = "steps:\n  - name: cargo-audit\n";
        assert_eq!(
            audit(&[
                (".crow/build.yaml", label),
                (".crow/prebuild-qualify-cargo-audit.yaml", qualify),
            ]),
            Some(false)
        );
    }

    #[test]
    fn manual_gate_commands_do_not_infer_primary_ci_options() {
        for path in [
            ".crow/manual-security.yaml",
            ".github/workflows/manual-gates.yaml",
        ] {
            let manual = WorkflowSnapshot {
                relative_path: PathBuf::from(path),
                content: "cargo audit && cargo test --all-features && cargo deny check".into(),
            };
            let build = WorkflowSnapshot {
                relative_path: PathBuf::from(".crow/build.yaml"),
                content: "cargo test --locked".into(),
            };
            let inference = CiInference::from_workflows(&[build, manual]).unwrap();
            assert_eq!(inference.all_features, Some(false), "{path}");
            assert_eq!(inference.with_audit, Some(false), "{path}");
            assert_eq!(inference.with_deny, Some(false), "{path}");
        }
    }
}
